//! HTTP 層。クライアントが話す API の口を生やす。
//!
//! 実運用のログから、Claude Code が叩くのは 3 つと分かっている:
//! `POST /v1/messages` / `POST /v1/messages/count_tokens` / `GET /v1/models`。
//! codex CLI 向けに `POST /v1/responses` も受ける (DR-0025)。どの形で受けたかは
//! [`RequestShape`] で転送側へ渡す — 経路の選び方も本文の扱い方もそこで変わる。

use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Form, Path as AxumPath, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{Instrument as _, error, warn};

use llm_gateway::config::{Authorization, Namespace};
use llm_gateway::credential::time::{now_unix, now_unix_ms};
use llm_gateway::credential::{CredentialId, CredentialPersistence};
use llm_gateway::egress::RequestShape;
use llm_gateway::gateway::Ingress;
use llm_gateway::{Error, Gateway, exchange};
use tokio::sync::broadcast::error::RecvError;

/// 転送するリクエストの上限。
///
/// 実測でクライアントは 250 KB 程度送ってくる。長い会話や画像が乗ると
/// 増えるので、上限は大きめに取る。無制限にしないのは、壊れた相手に
/// メモリを食い潰されないため。
const MAX_BODY: usize = 64 * 1024 * 1024;

pub mod socket;

/// どの口で出す Router か。違うのは運用系の口に呼び手の署名を求めるかだけ (DR-0043 決定 7)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// `[server] listen` の TCP。Caddy 越しに外の呼び手も読むので、`[callers]` があれば署名を求める。
    Tcp,
    /// `[server] unix` の socket。相手は socket の権限と peer の uid で決まり
    /// ([`socket::OperationsSocket`])、署名の層を掛けない。
    Unix,
}

/// TCP の口の Router。
pub fn router<P: CredentialPersistence + 'static>(gateway: Arc<Gateway<P>>) -> Router {
    router_for(gateway, Transport::Tcp)
}

/// `transport` の口で出す Router。道筋と handler は口に関わらず同じ。
pub fn router_for<P: CredentialPersistence + 'static>(
    gateway: Arc<Gateway<P>>,
    transport: Transport,
) -> Router {
    Router::new()
        // namespace 付き。`/ns-personal/v1/messages` のように使う。
        .route("/{ns}/v1/messages", post(messages))
        .route("/{ns}/v1/messages/count_tokens", post(messages))
        .route("/{ns}/v1/models", get(models))
        // codex CLI のような Responses API を話すクライアント (DR-0025)。
        .route("/{ns}/v1/responses", post(responses))
        // 付けなければ既定の namespace。単一の用途で使う分には意識しなくてよい。
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(messages))
        .route("/v1/models", get(models))
        .route("/v1/responses", post(responses))
        // gateway 自身の機能はここの下にまとめる (DR-0006)。
        .route("/llm-gateway/healthz", get(healthz))
        .route("/llm-gateway/version", get(version))
        .route("/llm-gateway/self", get(self_report))
        .merge(callers_only(Arc::clone(&gateway), transport))
        .route("/llm-gateway/login", get(login_index))
        .route("/llm-gateway/login/{name}/start", get(login_start))
        .route("/llm-gateway/login/{name}", post(login_finish))
        // Claude Code の疎通確認。答えるのは GET / HEAD だけで、他の動詞は
        // 同じ形の中継 (行き先 `api` の `/hello`) へそのまま回す。
        .route("/{ns}/api/hello", get(client_probe).fallback(passthrough))
        // 登録した行き先への無変換の中継 (DR-0030 §2)。上の固定の段 (`v1`) が
        // 先に当たるので、`v1` / `llm-gateway` / `llm` は行き先の名前にできない。
        .route("/{ns}/{upstream}/{*rest}", any(passthrough))
        .with_state(gateway)
}

/// 呼び手の署名を求める運用系の口 (DR-0043 決定 2)。`healthz` / `version` / `self` /
/// `login*` は監督者とブラウザが問う口なので、ここに入れない。
///
/// 確かめるのは handler ごとでなく層にする: pause の `Json` のような extractor より先に
/// 断り、求める口の一覧をこの 1 か所に置くため。層を掛けるかの切り替えもここだけで、
/// Unix socket の口 ([`Transport::Unix`]) では同じ道筋を層なしで出す。
fn callers_only<P: CredentialPersistence + 'static>(
    gateway: Arc<Gateway<P>>,
    transport: Transport,
) -> Router<Arc<Gateway<P>>> {
    let routes = Router::new()
        .route("/llm-gateway/usage", get(usage))
        .route("/llm-gateway/status", get(status))
        .route("/llm-gateway/stats", get(stats))
        .route("/llm-gateway/events", get(events))
        .route("/llm-gateway/keepalive/pause", post(keepalive_pause))
        .route("/llm-gateway/sessions", get(sessions))
        .route("/llm-gateway/sessions/{session_id}", get(session));
    match transport {
        Transport::Tcp => routes.route_layer(axum::middleware::from_fn_with_state(
            gateway,
            require_caller::<P>,
        )),
        Transport::Unix => routes,
    }
}

/// 401 の本文。署名し直せば通りうる段 (署名、未知の `kid`、期限切れ、`jti` の再利用、
/// 鍵が古い) をまとめた固定文で、どの段かは出さない。
const CALLER_UNAUTHORIZED: &str = "caller authentication failed; sign the request again";

/// 400 の本文。直さないと通らない段 (形、`alg` / `typ` / `kid` / `aud` / `iss`、時刻の欄)
/// をまとめた固定文。
const CALLER_BAD_REQUEST: &str =
    "the caller token is malformed or does not match this request; fix how the token is made";

/// `WWW-Authenticate` の値 (RFC 6750 §3)。scheme の後に auth-param が 1 つ以上要るので、
/// どれにも `realm` を付ける。Bearer の token が無い request (`Authorization` が無い、別の
/// 方式) には error code を付けず (§3.1)、token があって通らなければ 401 は invalid_token、
/// 400 は invalid_request。
const CHALLENGE_NO_TOKEN: &str = "Bearer realm=\"llm-gateway\"";
const CHALLENGE_INVALID_TOKEN: &str = "Bearer realm=\"llm-gateway\", error=\"invalid_token\"";
const CHALLENGE_INVALID_REQUEST: &str = "Bearer realm=\"llm-gateway\", error=\"invalid_request\"";

/// 呼び手の token を確かめ、通らなければ断る (DR-0043 決定 3・4・6)。
///
/// `aud` と比べるのは request line の path そのもの (percent-encode されたまま、query を
/// 含めない)。呼び手が送った文字列と gateway が受けた文字列が同じなので、両側で正規化を
/// 揃える仕事が無い。`[callers]` が空の unit は `verify_caller` が確かめずに通す。
///
/// SSE (`events`) も繋ぐ時のこの 1 回だけで、繋がった後の stream は確かめ直さない。
async fn require_caller<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .map(header::HeaderValue::as_bytes);
    let method = request.method().as_str();
    let path = request.uri().path();
    match gateway
        .verify_caller(authorization, method, path, now_unix)
        .await
    {
        Ok(_) => next.run(request).await,
        Err(reason) => refused_caller(method, path, authorization, reason),
    }
}

/// 呼び手を断る応答。落ちた段はログにだけ出し、応答は 401 / 400 ごとの固定文にする
/// (kid の有無や期限切れを外から探らせない、ns 認証の [`denied`] と同じ方針)。
fn refused_caller(
    method: &str,
    path: &str,
    authorization: Option<&[u8]>,
    reason: gateway_core::caller::Reason,
) -> Response {
    use gateway_core::caller::{Reason, Status};

    let (status, message, challenge) = match (reason, reason.status()) {
        (Reason::MissingAuthorization | Reason::NotBearer, _) => (
            StatusCode::UNAUTHORIZED,
            CALLER_UNAUTHORIZED,
            CHALLENGE_NO_TOKEN,
        ),
        (_, Status::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            CALLER_UNAUTHORIZED,
            CHALLENGE_INVALID_TOKEN,
        ),
        (_, Status::BadRequest) => (
            StatusCode::BAD_REQUEST,
            CALLER_BAD_REQUEST,
            CHALLENGE_INVALID_REQUEST,
        ),
    };
    // 名乗りは署名を確かめる前の値なので、制御文字を逃がす `?` で出す。
    let iss = authorization.and_then(claimed_iss);
    warn!(
        method,
        path,
        iss = ?iss,
        reason = %reason,
        status = status.as_u16(),
        "refused an operations caller"
    );
    let mut response = error_body(status, "authentication_error", message);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static(challenge),
    );
    response
}

/// ログに添える名乗り (claims の `iss`、署名を確かめる前の値)。読めなければ `None`。
/// 相手が書いた値なので、長さを抑える。
fn claimed_iss(authorization: &[u8]) -> Option<String> {
    use gateway_core::ns::jwt::{Compact, decode_object};

    const MAX_CHARS: usize = 64;
    let (_, token) = std::str::from_utf8(authorization)
        .ok()?
        .trim()
        .split_once(' ')?;
    let claims = decode_object(Compact::split(token.trim_start())?.payload)?;
    Some(
        claims
            .get("iss")?
            .as_str()?
            .chars()
            .take(MAX_CHARS)
            .collect(),
    )
}

fn html_page(title: &str, body: &str) -> Response {
    // 見た目に凝る場所ではないが、OS がダーク設定なら白背景で眩しくしない。
    const STYLE: &str = "<style>:root{color-scheme:light dark}\
body{font-family:system-ui,sans-serif;margin:2rem auto;max-width:40rem;padding:0 1rem;\
background:Canvas;color:CanvasText}\
input,button{font:inherit}\
.authorize{display:inline-block;padding:.8rem 1.2rem;border-radius:.4rem;background:LinkText;color:Canvas;text-decoration:none;font-weight:700}\
.copy-row{display:flex;gap:.5rem}\
.copy-row input{flex:1;min-width:0}\
input[type=text]{box-sizing:border-box;padding:.6rem .75rem;font-size:1.05rem;\
border:2px solid color-mix(in srgb,CanvasText 55%,Canvas);border-radius:.4rem;\
background:color-mix(in srgb,CanvasText 14%,Canvas);color:CanvasText;\
&:focus-visible{outline:3px solid color-mix(in srgb,LinkText 60%,transparent);outline-offset:1px;border-color:LinkText}}\
.code-field{display:grid;gap:.4rem;margin-bottom:1rem;font-weight:600;\
input{font-family:ui-monospace,monospace;font-size:1.15rem;font-weight:400;width:100%;padding:.8rem .9rem;\
border-color:color-mix(in srgb,CanvasText 75%,Canvas);&::placeholder{color:color-mix(in srgb,CanvasText 50%,Canvas)}}}\
button{padding:.6rem 1rem;border:2px solid color-mix(in srgb,CanvasText 45%,Canvas);border-radius:.4rem;\
background:color-mix(in srgb,CanvasText 10%,Canvas);color:CanvasText;cursor:pointer;\
&:focus-visible{outline:3px solid color-mix(in srgb,LinkText 60%,transparent);outline-offset:1px}}</style>";
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">{STYLE}<title>{}</title><body><main><h1>{}</h1>{}</main></body></html>",
        html_escape(title),
        html_escape(title),
        body
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn login_index<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
) -> Response {
    let mut rows = String::new();
    for (name, kind) in gateway.login_credentials() {
        let escaped = html_escape(&name);
        if kind == "claude_oauth" {
            let path_name = path_segment(&name);
            rows.push_str(&format!("<section><h2>{escaped}</h2><p><a href=\"/llm-gateway/login/{path_name}/start\">Log in</a></p></section>"));
        } else if kind == "codex_oauth" {
            rows.push_str(&format!("<section><h2>{escaped}</h2><p>Run <code>llm-gateway login --type codex_oauth {escaped}</code> locally.</p></section>"));
        }
    }
    html_page("llm-gateway login", &rows)
}

/// 認可 URL の input を全選択し、copy ボタンで clipboard へ書く。結果は数秒だけボタンの文言に出す。
const COPY_SCRIPT: &str = "const url=document.getElementById('authorize-url'),button=document.getElementById('copy-url');\
url.addEventListener('click',()=>url.select());\
button.addEventListener('click',async()=>{\
let label='Copied';\
try{await navigator.clipboard.writeText(url.value)}catch{url.select();label='Copy failed'}\
button.textContent=label;setTimeout(()=>button.textContent='Copy',2500)});";

async fn login_start<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let known = gateway
        .login_credentials()
        .iter()
        .find(|(candidate, _)| candidate == &name)
        .map(|(_, kind)| *kind);
    match known {
        None => html_page(
            "Credential not found",
            "<p>No configured credential has that name.</p>",
        )
        .map_status(StatusCode::NOT_FOUND),
        Some(kind) if kind != "claude_oauth" => html_page(
            "Web login unavailable",
            "<p>Web login is available only for claude_oauth credentials.</p>",
        )
        .map_status(StatusCode::BAD_REQUEST),
        Some(_) => {
            let authorization = llm_gateway::credential::oauth::begin_web();
            let authorize_url = authorization.url().to_owned();
            match gateway.begin_web_login(&name, "claude_oauth", authorization, now_unix()) {
                Ok(_) => {
                    let title = format!("Authorize {name}");
                    let path_name = path_segment(&name);
                    let escaped_url = html_escape(&authorize_url);
                    let body = format!(
                        "<p><a class=\"authorize\" href=\"{escaped_url}\" target=\"_blank\" rel=\"noopener\">Open authorization</a></p>\
                         <p>Wrong browser profile for this account? Copy the URL and open it in the right one.</p>\
                         <div class=\"copy-row\"><input type=\"text\" id=\"authorize-url\" readonly aria-label=\"Authorization URL\" value=\"{escaped_url}\"><button type=\"button\" id=\"copy-url\">Copy</button></div>\
                         <ol><li>Approve access in the new tab.</li><li>Copy the code shown in the console.</li><li>Paste it below.</li><li>Select Save.</li></ol>\
                         <form method=\"post\" action=\"/llm-gateway/login/{path_name}\"><label class=\"code-field\">Authorization code <input type=\"text\" name=\"code\" required autocomplete=\"off\" spellcheck=\"false\" placeholder=\"code#state\"></label><button type=\"submit\">Save</button></form>\
                         <script>{COPY_SCRIPT}</script>",
                    );
                    html_page(&title, &body)
                }
                Err(error) => login_error(error),
            }
        }
    }
}

fn path_segment(value: &str) -> String {
    let mut url = url::Url::parse("http://local/").expect("the base URL is constant");
    url.path_segments_mut()
        .expect("an HTTP URL accepts path segments")
        .push(value);
    url.path().trim_start_matches('/').to_owned()
}

trait ResponseStatus {
    fn map_status(self, status: StatusCode) -> Response;
}
impl ResponseStatus for Response {
    fn map_status(mut self, status: StatusCode) -> Response {
        *self.status_mut() = status;
        self
    }
}

async fn finish_web_login<P: CredentialPersistence + 'static>(
    gateway: &Gateway<P>,
    name: &str,
    auth: llm_gateway::credential::oauth::WebAuthorization,
    code: &str,
    exchange_url: Option<&str>,
    verify_url: Option<&str>,
) -> Response {
    match auth.finish_at(code, exchange_url, verify_url).await {
        Ok(tokens) => match gateway
            .save_web_login(name, llm_gateway::credential::Kind::Claude, &tokens)
            .await
        {
            Ok(()) => html_page(
                "Authorization succeeded",
                &format!(
                    "<p>Credential <code>{}</code> was updated.</p>",
                    html_escape(name)
                ),
            ),
            Err(error) => login_error(error),
        },
        Err(error) => login_error(error),
    }
}

#[derive(Deserialize)]
struct LoginForm {
    code: String,
}

fn pasted_code(value: &str) -> Result<(&str, Option<&str>), &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Err("Paste the authorization code shown by Anthropic.");
    }
    match value.split_once('#') {
        Some((code, state)) if code.is_empty() || state.is_empty() => {
            Err("The authorization code must be code#state, or a code without #.")
        }
        Some((code, state)) => Ok((code, Some(state))),
        None => Ok((value, None)),
    }
}

async fn login_finish<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    AxumPath(name): AxumPath<String>,
    Form(form): Form<LoginForm>,
) -> Response {
    let (code, state) = match pasted_code(&form.code) {
        Ok(value) => value,
        Err(message) => {
            return html_page(
                "Authorization failed",
                &format!("<p>{}</p>", html_escape(message)),
            )
            .map_status(StatusCode::BAD_REQUEST);
        }
    };
    let auth = match gateway.take_web_login(&name, state, now_unix()) {
        Ok(auth) => auth,
        Err(error) => return login_error(error),
    };
    finish_web_login(&gateway, &name, auth, code, None, None).await
}

fn login_error(error: Error) -> Response {
    html_page(
        "Authorization failed",
        &format!(
            "<p>{}</p><p>Start authorization again and retry.</p>",
            html_escape(&error.to_string())
        ),
    )
    .map_status(StatusCode::BAD_REQUEST)
}

/// 生きているかだけを返す。
///
/// 前段のロードバランサが数秒ごとに叩く前提なので、認証も namespace も
/// 持たず、credential にも upstream にも触らない。
///
/// 業務のエンドポイントを死活監視に使うと、そのエンドポイントの認証方針が
/// 監視側に縛られる。実際 `/v1/models` を監視に使っていたために、
/// 既定 namespace へ認証をかけると監視が 401 で落ちて全断する状態になっていた。
/// 責務が違うものを同じ口にしない。
///
/// `/llm-gateway/` の下に置くのは、upstream の API 名と衝突しないため
/// (DR-0006)。裸で `/healthz` に置くと、upstream がその名前を使い始めたときに
/// こちらが避難することになる。
async fn healthz() -> Response {
    (StatusCode::OK, "ok").into_response()
}

/// クライアントの疎通確認 (`/ns-<ns>/api/hello`) に、認証なしで 200 を返す。
///
/// Claude Code は `ANTHROPIC_BASE_URL` に対して `HEAD {base}/api/hello` を
/// Authorization 無しで数秒おきに送り、結果は捨てる。namespace の認証に回すと、
/// `jwt` の namespace では token の拒否が WARN で積もるだけになる。届いたことを
/// 返せば足りるので、upstream にも流さない。HEAD は `get` が受けて本文を落とす。
///
/// 答えるのは設定にある namespace だけで、無い名前は他の口と同じく 404。
/// healthz と違って namespace の下に置くのは、クライアントが base URL の下へ
/// 送ってくるから。
async fn client_probe<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    AxumPath(ns): AxumPath<String>,
) -> Response {
    let Some(ns_name) = ns.strip_prefix("ns-") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if gateway.namespace(ns_name).is_none() {
        return unknown_namespace(ns_name, &gateway.namespace_names());
    }
    StatusCode::OK.into_response()
}

/// この**プロセスが載せている**版を返す。
///
/// ディスクの binary を読み直すのではなく、走っている自分が焼き込まれた版を
/// 答える。入れ替えたのに上げ直していない台を見つけられるのは、走っている側
/// にしか言えないこの答えがあるからである (DR-0028 決定 9)。
///
/// 認証を掛けないのは healthz と同じ扱い。版そのものは秘密ではなく、境界は
/// 手前で引く。
async fn version() -> Response {
    json_utf8(Json(
        serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }),
    ))
}

/// 走っている本人の状態を返す (版と、見る側が追いつけずに落とした知らせの数)。
///
/// 一時ダンプ (DR-0038) が動いていれば、その系列も並べる。
///
/// 版も本人にしか言えない自己申告なので、ここに同居させる。監督者は
/// `daemon status` の各行をこの 1 回の問い合わせから埋める (DR-0028 決定 9)。
/// 落とした数は起動からの累積で、0 でも欄を出す — 数えていることが分かる
/// ように (DR-0012)。
///
/// 認証を掛けないのは healthz と同じ扱い。監督者は呼び手の鍵を持たずにここを
/// 問い、答えにも会話や認証情報の状態は無い (DR-0043 決定 2)。
async fn self_report<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
) -> Response {
    let mut report = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "boot": gateway.events().boot(),
        "events": { "dropped": gateway.events().dropped() },
    });
    // 動いている一時ダンプの系列 (DR-0038 決定 12)。止め忘れに気づけるよう
    // 動いている間だけ出し、本文の置き場は載せない。
    let dumping = gateway.dumps().running(now_unix_ms());
    if !dumping.is_empty() {
        report["dump"] = json!(dumping);
    }
    json_utf8(Json(report))
}

/// 経路 (`[routes.<name>]`) ごとの利用状況を返す。1 件の `name` は経路の名前。
///
/// 呼び手の認証は [`callers_only`] の層が持つ (DR-0043)。出すのは使用率・
/// リセット時刻・フラグだけで、token も organization id も出さない。
///
/// `?refresh=true` のときだけ能動プローブに入る。既定を便乗のみにするのは、
/// usage の確認が usage を勝手に消費する構図を避けるため。
async fn usage<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let refresh = wants_refresh(request.uri().query());
    json_utf8(Json(gateway.usage_report(refresh).await))
}

/// 頼まれた会話への cache keepalive を止める (DR-0024 §2 の pause API)。
///
/// 呼び手の認証は [`callers_only`] の層が持ち、body は署名で覆わない (DR-0043
/// 決定 3)。できるのは会話の控えを落とすことだけで、転送も認証情報も動かない。
///
/// 解除の口は持たない。その会話から実リクエストが 1 本来れば、そこで控えが
/// 置き直される (DR-0027 決定 3)。
async fn keepalive_pause<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    body: Json<PauseRequest>,
) -> Response {
    gateway.pause_keepalive(&body.session_id);
    json_utf8(Json(json!({"session_id": body.session_id, "paused": true})))
}

#[derive(Deserialize)]
struct PauseRequest {
    session_id: String,
}

/// この会話の cache / keepalive の状態を返す (DR-0042 決定 1)。
///
/// 控えと経路の印の写しで、期限が過ぎたか・経路が使えるかの判定はしない。
/// 控えの無い会話は `series: []` の 200 — gateway は「無い会話」と「控えの
/// 無い会話」を区別できないので、エラーにしない。本文は載せない。
///
/// `Access-Control-Allow-Origin` は付けない。呼び手はサーバ (ccmsg) で、
/// ブラウザが直接読む使い方は無い (DR-0042 決定 4)。呼び手の認証は
/// [`callers_only`] の層が持つ (DR-0043)。
async fn session<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    // 控えの読み出し (同期のファイル I/O) は Keepalive が blocking の枠へ出すので、ここで待っても転送や予定を回す worker は塞がない。
    json_utf8(Json(gateway.session(&session_id).await))
}

/// 控えのある会話の一覧を返す (DR-0042 決定 2)。`?ns=<name>` でその面を
/// 通った系列だけに絞る。
///
/// 扱いは [`session`] と同じ (判定しない、本文を載せない、
/// `Access-Control-Allow-Origin` を付けない)。
async fn sessions<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let ns = requested_ns(request.uri().query());
    // 全件の読み出しも session と同じく blocking の枠で行われる。
    json_utf8(Json(gateway.sessions(ns.as_deref()).await))
}

/// `?ns=<name>` を読む。付いていなければ絞らない。
///
/// path の session_id と同じく percent-decode した値で比べる。
fn requested_ns(query: Option<&str>) -> Option<String> {
    url::form_urlencoded::parse(query?.as_bytes())
        .find(|(key, _)| key == "ns")
        .map(|(_, value)| value.into_owned())
}

/// configured upstream の公式状態と実測状態を返す。
async fn status<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let refresh = wants_refresh(request.uri().query());
    json_utf8(Json(gateway.status_report(refresh).await))
}

/// 自前の JSON 応答に文字コードを明示する。
///
/// JSON は仕様上 UTF-8 だが、`charset` の無い `application/json` を
/// レガシーな文字コードで描画するブラウザがあり、日本語の note が化ける。
/// 触るのは gateway 自身が組み立てる応答だけで、upstream の透過分には
/// 手を入れない。
fn json_utf8(body: impl IntoResponse) -> Response {
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp
}

/// 転送のたびに起きたことを流し続ける (DR-0012)。
///
/// SSE で返す。届くのは**繋いだ後**に起きた分だけで、過去には遡らない。
/// 見ている側が遅れて取りこぼしても、こちらは詰まらない (落として先へ進む)。
///
/// 呼び手の認証は [`callers_only`] の層が繋ぐ時の 1 回だけ持ち、繋がった後の
/// stream は確かめ直さない (DR-0043 決定 3)。流すのは「いつ・どの会話が・どの
/// 経路に当たったか」までで、本文もトークン数も載せない。
///
/// どの生成元からでも読めるようにしておく。`[callers]` の無い unit ではブラウザ
/// から直接開いて様子を見られる。`[callers]` のある unit ではブラウザは署名の
/// header を付けられないので届かないが、生成元で絞っても守れるものは増えない。
async fn events<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
) -> impl IntoResponse {
    let watching = gateway.events().subscribe();

    let stream = futures_util::stream::unfold(watching, |mut watching| async move {
        loop {
            match watching.recv().await {
                Ok(event) => {
                    return Some((
                        Ok::<SseEvent, std::convert::Infallible>(sse_line(&event)),
                        watching,
                    ));
                }
                // 追いつけなかった分は諦めて先へ進む。5 分の残りを数える相手に、
                // 遅れて届いた開始時刻を渡しても使い道がない。
                Err(RecvError::Lagged(missed)) => {
                    warn!(missed, "could not deliver all events");
                }
                // 流す側が畳まれた。gateway が終わるとき以外は起きない。
                Err(RecvError::Closed) => return None,
            }
        }
    });

    // 何も起きない時間が続いても、経路上の中継に切られないよう合図を送る。
    let sse =
        Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(20)));
    ([(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")], sse)
}

/// 1 件を SSE の 1 通にする。
///
/// `id:` には通し番号を載せる。再接続する EventSource は `Last-Event-ID` で
/// これを返してくるが、履歴を持たないので読まない (送り直さない)。
///
/// 載せるのは自分で組み立てた構造体だけなので、JSON にできない事態は
/// 起きない。それでも配信を止めないよう、万一のときは空の 1 通を送る。
fn sse_line(notice: &llm_gateway::events::Notice) -> SseEvent {
    SseEvent::default()
        .event(notice.name())
        .id(notice.seq().to_string())
        .json_data(notice)
        .unwrap_or_else(|e| {
            error!(%e, "cannot serialize the event to JSON");
            SseEvent::default().comment("unserializable")
        })
}

/// 使用量の日次集計を返す (DR-0011)。
///
/// 呼び手の認証は [`callers_only`] の層が持つ (DR-0043)。出すのはトークン数
/// だけで、何を書いたかは残していない。
///
/// `?days=N` で直近 N 日に絞る。既定を 7 日にするのは、全期間を返すと日が
/// 経つほど応答が伸びるため。`days=0` なら全部。
async fn stats<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let days = match requested_days(request.uri().query()) {
        Ok(days) => days,
        Err(message) => return client_error("stats", StatusCode::BAD_REQUEST, &message),
    };
    json_utf8(Json(gateway.stats_report(days, now_unix_ms())))
}

/// 既定で見せる日数。
const DEFAULT_DAYS: usize = 7;

/// `?days=N` を読む。付いていなければ既定。
///
/// 上限で抑えるのは、日数を秒に直す掛け算が桁あふれするため。抑えないと
/// 絞り込みの起点が未来に回って全部消える。
fn requested_days(query: Option<&str>) -> Result<usize, String> {
    let Some(raw) = query.and_then(|q| {
        q.split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == "days")
            .map(|(_, v)| v)
    }) else {
        return Ok(DEFAULT_DAYS);
    };
    raw.parse::<usize>()
        .map(|days| days.min(llm_gateway::stats::MAX_DAYS))
        .map_err(|_| format!("`days` must be a whole number, got `{raw}`"))
}

/// `?refresh=true` が付いているか。
///
/// 値を見るのは、`?refresh=false` を「付いている」と読むと、消費しない側を
/// 選んだつもりの相手に実リクエストを投げることになるため。
fn wants_refresh(query: Option<&str>) -> bool {
    query.is_some_and(|q| {
        q.split('&')
            .filter_map(|pair| pair.split_once('='))
            .any(|(k, v)| k == "refresh" && matches!(v, "true" | "1"))
    })
}

/// パスの先頭から namespace 名を取り出す。
///
/// `/ns-personal/v1/messages` → `personal`。接頭辞を付けるのは、
/// namespace 名と API のパスを見分けるため (`/v1/...` と衝突しない)。
fn namespace_of(path: &str) -> &str {
    path.strip_prefix('/')
        .and_then(|rest| rest.split('/').next())
        .and_then(|first| first.strip_prefix("ns-"))
        .filter(|name| !name.is_empty())
        .unwrap_or(llm_gateway::config::DEFAULT_NAMESPACE)
}

/// upstream へ送るパス。namespace の部分を落とす。
///
/// `/ns-personal/v1/messages` → `/v1/messages`。upstream は namespace を
/// 知らないので、こちらの都合で付けた分は取り除いて渡す。
fn upstream_path(path: &str) -> &str {
    let Some(rest) = path.strip_prefix('/') else {
        return path;
    };
    match rest.split_once('/') {
        // `/ns-xxx` の分 (先頭の `/` と名前) を飛ばす。
        Some((first, _)) if first.starts_with("ns-") => &path[1 + first.len()..],
        _ => path,
    }
}

/// namespace の方針を Messages 形式の正規形へ反映する。
fn request_type(value: Option<&Value>) -> Option<String> {
    value
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn apply_thinking_display(body: &mut Value, display: Option<llm_gateway::config::ThinkingDisplay>) {
    let Some(display) = display else {
        return;
    };
    let Some(body) = body.as_object_mut() else {
        return;
    };
    // `disabled` には display が意味を持たず、`between_tools` (Sonnet 5.5 等) は
    // `type` 以外の欄を受け付けない (公式: `display`・`budget_tokens`・
    // `block_binding` を並べると 400)。どちらもクライアントの指定のまま送る。
    if matches!(
        request_type(body.get("tool_choice")).as_deref(),
        Some("any" | "tool")
    ) || matches!(
        request_type(body.get("thinking")).as_deref(),
        Some("disabled" | "between_tools")
    ) {
        return;
    }
    // assistant prefill (末尾が assistant メッセージ) は thinking と全面非互換
    // (公式 docs: You can't pre-fill the assistant response while thinking is on)。
    // 権限判定 classifier 等が使うため、触ると 400 で全滅する (実測 2026-08-14)。
    if body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| m.last())
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("assistant")
    {
        return;
    }

    // thinking 指定が無い request には注入しない。thinking がデフォルト off /
    // adaptive 非対応のモデル (haiku 4.5 等) で thinking を勝手に有効化したり
    // 400 (adaptive thinking is not supported) にしたりするため (実測 2026-08-14)。
    // display の上書きは、クライアントが thinking を使うと明示した request だけ。
    if let Some(Value::Object(thinking)) = body.get_mut("thinking") {
        thinking.insert(
            "display".to_owned(),
            Value::String(display.as_str().to_owned()),
        );
    }
}

/// upstream へ渡して、返ってきたものをそのまま返す。
async fn messages<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    forward(gateway, request, RequestShape::Messages).await
}

/// Responses 形式の受け口 (DR-0025)。
///
/// 本文は model 欄の解決以外そのままで、応答も無変換で返す。認証だけ
/// gateway が差し替える。
async fn responses<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    forward(gateway, request, RequestShape::Responses).await
}

/// 1 本を転送する。受け口ごとに違うのは、受けた本文の形だけ。
async fn forward<P: CredentialPersistence + 'static>(
    gateway: Arc<Gateway<P>>,
    request: Request,
    shape: RequestShape,
) -> Response {
    let (parts, body) = request.into_parts();
    let uri = parts.uri.clone();

    // このリクエストに番号を振る。以降のログは全部この下に入るので、
    // 節目 (本文を受け取った / ヘッダが返った / 流し始めた / 終端) を
    // 突き合わせられる。番号を振るのは本文を読む前 — 読むのにかかった
    // 時間も、この番号の下に残したい。
    let (span, seq) = exchange::request_span_numbered();
    // 断るときのログにも載せるので、経路が決まる前に取り出しておく。
    let ns_name = namespace_of(uri.path()).to_owned();

    // Design rationale: 応答は流すのに、要求は全部読んでから渡す。
    //
    // 要求の本文は 1 回で終わらない。どのモデルかを読まないと経路が決まらず
    // (`Gateway::forward` の `model_of`)、決まった経路は上から順に試すので、
    // 断られるたびに同じ本文を次の upstream へ送り直す。beta フラグを落として
    // の送り直し (DR-0003) も同じ本文をもう 1 度使う。しかも送る内容は経路
    // ごとに違う — 短い名前の解決や Bedrock の名前空間付与で `model` を
    // 書き換えるため、経路の数だけ別の本文ができる。読み流しの本文は 1 度
    // しか読めないので、この作りとは両立しない。
    //
    // 部分的に読んで `model` だけ差し替える手もあるが、JSON のキーの順は
    // 決まっておらず `model` が長い `messages` の後ろに来ることもある。
    // 結局そこまで抱えることになるうえ、送り直しのために抱え続ける必要は
    // 変わらない。上限 (`MAX_BODY`) までのメモリを見込むのはその代償。
    let receiving = Instant::now();
    // ns 認証はヘッダだけで決まるので、本文を読む前に判定しておく。断る・答える
    // 順 (本文が読めない → JSON でない → ns が無い → 認証に断られる) は変えない。
    let headers = collect_headers(&parts.headers);
    let ns = gateway.namespace(&ns_name);
    let verdict = ns.as_ref().map(|ns| {
        let presented = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        ns.auth.verify(&ns_name, presented)
    });
    // 一時ダンプは、ns 認証を通した 1 本をヘッダの時点で書き始める (DR-0038
    // 決定 9)。動いている系列が無ければ atomic の load 1 つで抜ける。
    let dumping = match &verdict {
        Some(Authorization::Accepted(_) | Authorization::Open) => {
            gateway
                .dumps()
                .capture_head(|| llm_gateway::dump::RequestHead {
                    ns: ns_name.clone(),
                    seq,
                    received_at: now_unix_ms(),
                    method: parts.method.to_string(),
                    path: uri.path().to_owned(),
                    headers: headers.clone(),
                })
        }
        _ => None,
    };
    let bytes = match read_body(body, MAX_BODY).await {
        Ok(bytes) => bytes,
        Err(unread) => {
            // 受け取りきれなかった分も、受けたまま残す (何を送ってきたかが調査の材料)。
            if let Some(capture) = &dumping {
                capture.body(llm_gateway::dump::RequestBody {
                    body_end_at: now_unix_ms(),
                    body: unread.received,
                    error: Some(unread.kind),
                    stream: false,
                    model: None,
                });
                capture.headers_sent();
            }
            return span.in_scope(|| {
                client_error(
                    &ns_name,
                    StatusCode::BAD_REQUEST,
                    &format!("cannot read the body: {}", unread.reason),
                )
            });
        }
    };
    // 大きさは受け取った実バイト数で数える。Content-Length は手前の
    // プロキシが chunked で渡してくると付かないが、こちらは必ず取れる。
    exchange::record_request_body(&span, bytes.len(), receiving.elapsed());
    let body_end_at = now_unix_ms();

    let mut json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            if let Some(capture) = &dumping {
                capture.body(llm_gateway::dump::RequestBody {
                    body_end_at,
                    body: bytes.clone(),
                    error: Some("invalid_json"),
                    stream: false,
                    model: None,
                });
                capture.headers_sent();
            }
            return span.in_scope(|| {
                client_error(
                    &ns_name,
                    StatusCode::BAD_REQUEST,
                    &format!("cannot be read as JSON: {e}"),
                )
            });
        }
    };
    if let Some(capture) = &dumping {
        capture.body(llm_gateway::dump::RequestBody {
            body_end_at,
            body: bytes.clone(),
            error: None,
            stream: json.get("stream").and_then(Value::as_bool).unwrap_or(false),
            model: json.get("model").and_then(Value::as_str).map(str::to_owned),
        });
    }

    let (Some(ns), Some(verdict)) = (ns, verdict) else {
        return span.in_scope(|| unknown_namespace(&ns_name, &gateway.namespace_names()));
    };
    if let Some(denied) = span.in_scope(|| denied(&ns_name, &verdict)) {
        return denied;
    }
    let principal = match verdict {
        Authorization::Accepted(principal) => Some(principal),
        _ => None,
    };
    // namespace の thinking 方針は Messages 形式の欄に書く指示。Responses 形式の
    // 本文には置き場所が無いので当てない (DR-0025)。
    if shape == RequestShape::Messages {
        let before = dumping.as_ref().map(|_| json.get("thinking").cloned());
        apply_thinking_display(&mut json, ns.thinking_display);
        if let (Some(capture), Some(before)) = (&dumping, before)
            && json.get("thinking") != before.as_ref()
            && let Some(display) = ns.thinking_display
        {
            capture.note_rewrite("thinking_display", Value::from(display.as_str()));
        }
    }

    let path = upstream_path(uri.path()).to_owned();
    let query = uri.query().map(str::to_owned);

    match gateway
        .forward_dumping(
            principal.as_ref(),
            &ns,
            &ns_name,
            Ingress {
                path: &path,
                query: query.as_deref(),
                shape,
            },
            json,
            headers,
            dumping.as_ref(),
        )
        .instrument(span.clone())
        .await
    {
        Ok(forwarded) => {
            let upstream = forwarded.response;
            // 本文は upstream から読んだ所で書いてある。ここで書くのはクライアント
            // へ返す側の節目。
            let dumping = dumping.map(|capture| {
                capture.headers_sent();
                capture.settling()
            });
            // 応答が閉じたら 1 通流す (DR-0012)。下書きは経路が決まった時点で
            // 作ってあり、終わり方を入れるのは本文の終端。
            let completion = forwarded.completion;
            let mut resp = Response::builder().status(upstream.status);
            for (name, value) in upstream.headers.iter() {
                resp = resp.header(name, value);
            }

            // 本文は読まずに流す。SSE はここを通り抜けるだけ。包むのは
            // 終端 (流し切った / 途切れた / 中断された) を残すためと、
            // 使用量を覗くため — 応答の本文にしか載らないので、中継の内側で
            // 覗く (DR-0011)。覗くだけで、流れるバイト列は変わらない。読む役は
            // 答えた provider が作ったものが載っている (DR-0014 §4)。
            resp.body(Body::from_stream(
                exchange::observe(
                    upstream.body,
                    forwarded.usage,
                    Arc::clone(gateway.stats()),
                    exchange::Attribution {
                        at: now_unix(),
                        credential: forwarded.credential.as_ref().map(CredentialId::as_str),
                        model: &forwarded.model,
                        origin: &forwarded.origin,
                        pricing: forwarded.pricing.as_ref(),
                    },
                    span.clone(),
                )
                .with_dump(dumping)
                .with_completion(completion),
            ))
            .unwrap_or_else(|e| {
                span.in_scope(|| {
                    client_error(
                        &ns_name,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("could not build the response: {e}"),
                    )
                })
            })
        }
        Err(e) => {
            let response = span.in_scope(|| error_response(&ns_name, &e));
            // gateway が自分で組んだエラーを返す (`adopted: null`)。upstream が
            // 答えていた試行があれば、その本文は書いてある。
            if let Some(capture) = dumping {
                capture.headers_sent();
            }
            response
        }
    }
}

/// 読み切れなかった本文。
struct Unread {
    /// `too_large` (上限を超えた) か `truncated` (途中で切れた)。
    kind: &'static str,
    /// そこまでに受けた分。
    received: axum::body::Bytes,
    reason: String,
}

/// 本文を上限まで読む。読み切れなかった時も、そこまでに受けた分を返す
/// (一時ダンプが受けたまま残す、DR-0038 決定 9)。
async fn read_body(body: Body, limit: usize) -> Result<axum::body::Bytes, Unread> {
    use futures_util::StreamExt as _;

    let mut stream = body.into_data_stream();
    let mut received = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => {
                if received.len() + chunk.len() > limit {
                    let room = limit - received.len();
                    received.extend_from_slice(&chunk[..room]);
                    return Err(Unread {
                        kind: "too_large",
                        received: received.into(),
                        reason: "length limit exceeded".to_owned(),
                    });
                }
                received.extend_from_slice(&chunk);
            }
            Err(e) => {
                return Err(Unread {
                    kind: "truncated",
                    received: received.into(),
                    reason: e.to_string(),
                });
            }
        }
    }
    Ok(received.into())
}

/// 登録した行き先へ無変換で中継する (DR-0030 §2 / §4)。
///
/// 通すかどうかの判定 (未登録の行き先・許可外の `METHOD パス` は 404 / 405) と
/// 認証の差し替えは [`Gateway::relay`]。ここは namespace の解決と ns 認証、
/// 応答の組み立てだけを持つ。本文は読まずにそのまま流す。
async fn passthrough<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    // `/ns-<ns>/<upstream>/<rest>`。axum が 3 段以上を保証している。
    let mut segments = path.trim_start_matches('/').splitn(3, '/');
    let (Some(first), Some(upstream), Some(rest)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // 中継は namespace の下にだけ置く (DR-0006)。付けない形は持たない。
    // 予約名の段 (`/ns-x/llm-gateway/...` 等) は gateway 自身の口の続きで、
    // 行き先ではない。ns の有無や認証に関わらず、そこには何も無い。
    let Some(ns_name) = first.strip_prefix("ns-") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if llm_gateway::config::RESERVED_UPSTREAM_NAMES.contains(&upstream) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(ns) = gateway.namespace(ns_name) else {
        return unknown_namespace(ns_name, &gateway.namespace_names());
    };
    let presented = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let principal = match ns.auth.verify(ns_name, presented) {
        Authorization::Accepted(principal) => principal,
        // 検査しない ns でも、下流 (allowlist・知らせ) が見るのは主体だけ。
        Authorization::Open => llm_gateway::config::Principal {
            ns: ns_name.to_owned(),
            subject: None,
            kid: None,
        },
        refused @ (Authorization::WrongToken | Authorization::Rejected(_)) => {
            return denied(ns_name, &refused)
                .unwrap_or_else(|| StatusCode::UNAUTHORIZED.into_response());
        }
    };

    let rest_path = format!("/{rest}");
    let query = parts.uri.query();
    let relayed = gateway
        .relay(llm_gateway::passthrough::Relay {
            principal,
            ns_allow: &ns.allow,
            upstream,
            method: parts.method.clone(),
            path: &rest_path,
            query,
            headers: &parts.headers,
            body: body.into_data_stream(),
        })
        .await;

    use llm_gateway::passthrough::Refusal;
    match relayed {
        Ok(relayed) => {
            let resp = relayed.response;
            let status = resp.status();
            let mut headers = llm_gateway::passthrough::relayed_response_headers(resp.headers());
            if let Some(quota) = &relayed.quota {
                put_quota(&mut headers, quota, None);
            }
            let mut out = Response::new(Body::from_stream(resp.bytes_stream()));
            *out.status_mut() = status;
            *out.headers_mut() = headers;
            out
        }
        Err(Refusal::RateLimited(exceeded)) => {
            let mut out = refused(
                ns_name,
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                &format!(
                    "the gateway's `{}` limit for upstream `{upstream}` is used up; retry after {}s",
                    exceeded.bucket, exceeded.retry_after_secs
                ),
            );
            put_quota(
                out.headers_mut(),
                &exceeded.quota,
                Some(exceeded.retry_after_secs),
            );
            out
        }
        Err(refusal) => {
            let status =
                StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let message = match &refusal {
                // 未登録と namespace の allowlist 外は同じ文言にする。分けると、
                // その namespace に見せていない行き先があるかを外から探れる。
                Refusal::UnknownUpstream | Refusal::NsAllow { method_only: false } => format!(
                    "`{} {rest_path}` on `{upstream}` is not available in namespace `{ns_name}`",
                    parts.method
                ),
                Refusal::NsAllow { method_only: true } => format!(
                    "`{}` is not allowed for `{rest_path}` on `{upstream}` in namespace `{ns_name}`",
                    parts.method
                ),
                Refusal::UnsafePath => format!(
                    "`{rest_path}` could be read as another path upstream (`..`, `.`, `//`, `\\` or an encoded `/` `.` `\\`); send the plain path"
                ),
                Refusal::UpstreamAllow { method_only: false } => format!(
                    "`{} {rest_path}` is not in the allow list of upstream `{upstream}`",
                    parts.method
                ),
                Refusal::UpstreamAllow { method_only: true } => format!(
                    "`{}` is not allowed for `{rest_path}` on upstream `{upstream}`",
                    parts.method
                ),
                // 詳細 (秘密のファイルの置き場や io のエラー) はログにだけ残す。
                // 本文に載せると、手元のパスがクライアントへ漏れる。
                Refusal::Secret(reason) => {
                    warn!(ns = %ns_name, %upstream, %reason, "cannot use the upstream secret");
                    "upstream secret unavailable".to_owned()
                }
                Refusal::Unreachable(reason) => {
                    warn!(ns = %ns_name, %upstream, %reason, "cannot reach the upstream");
                    "upstream unreachable".to_owned()
                }
                Refusal::RateLimitUnavailable(reason) => {
                    warn!(ns = %ns_name, %upstream, %reason, "cannot count the upstream limits");
                    "rate limit counts unavailable".to_owned()
                }
                Refusal::RateLimited(_) => unreachable!("answered above"),
            };
            let kind = match refusal {
                Refusal::UnknownUpstream
                | Refusal::UnsafePath
                | Refusal::NsAllow { method_only: false }
                | Refusal::UpstreamAllow { method_only: false } => "not_found_error",
                Refusal::NsAllow { method_only: true }
                | Refusal::UpstreamAllow { method_only: true } => "invalid_request_error",
                Refusal::Secret(_)
                | Refusal::Unreachable(_)
                | Refusal::RateLimited(_)
                | Refusal::RateLimitUnavailable(_) => "api_error",
            };
            let unavailable = matches!(refusal, Refusal::RateLimitUnavailable(_));
            let mut out = refused(ns_name, status, kind, &message);
            if unavailable {
                // 枠が埋まったのではなく数えられない (運用の異常)。直るまでの目安は
                // 分からないので、次の分の窓で読み直す目安を渡す。
                out.headers_mut()
                    .insert("retry-after", axum::http::HeaderValue::from(60u64));
            }
            out
        }
    }
}

/// gateway 自身のバケットの残量を応答に載せる (DR-0030 §3)。
///
/// 上流が同名のヘッダを返していても落とす。2 つの枠の値が混ざると、どちらで
/// 止まったのか読めなくなる。`X-RateLimit-Reset` は窓が終わるまでの残り秒。
fn put_quota(
    headers: &mut HeaderMap,
    quota: &llm_gateway::passthrough::Quota,
    retry_after_secs: Option<u64>,
) {
    for name in [
        "x-ratelimit-limit",
        "x-ratelimit-remaining",
        "x-ratelimit-reset",
        "retry-after",
    ] {
        headers.remove(name);
    }
    let mut put = |name: &'static str, value: u64| {
        headers.insert(name, axum::http::HeaderValue::from(value));
    };
    put("x-ratelimit-limit", quota.limit);
    put("x-ratelimit-remaining", quota.remaining);
    put("x-ratelimit-reset", quota.reset_secs);
    if let Some(secs) = retry_after_secs {
        put("retry-after", secs);
    }
}

/// 使えるモデルの一覧。クライアントのモデル選択に出る。
///
/// 何が見えるかは namespace ごとに違う。
async fn models<P: CredentialPersistence + 'static>(
    State(gateway): State<Arc<Gateway<P>>>,
    request: Request,
) -> Response {
    let ns_name = namespace_of(request.uri().path()).to_owned();
    let Some(ns) = gateway.namespace(&ns_name) else {
        return unknown_namespace(&ns_name, &gateway.namespace_names());
    };
    if let Some(denied) = rejection(&ns, &ns_name, request.headers()) {
        return denied;
    }

    if list_shape(request.headers()) == ListShape::Codex {
        // codex は自分の版を `client_version` に添えて聞いてくる。upstream は
        // これで見せる範囲を決めるので、こちらの版に置き換えずそのまま渡す。
        let client_version = client_version(request.uri().query());
        let models = match gateway.codex_models(&ns, &client_version).await {
            Ok(models) => models,
            // 取れなくても空で返す。codex CLI は空の一覧を「差し替えるものが
            // 無い」と読んで内蔵の記述を使い続けるので、こちらの一時的な不調が
            // 向こうの起動を止めない。
            Err(e) => {
                warn!(namespace = %ns_name, %e, "cannot describe the models for a codex client");
                Vec::new()
            }
        };
        return json_utf8(Json(json!({"models": models})));
    }

    let data: Vec<Value> = gateway
        .models(&ns)
        .await
        .into_iter()
        .map(|id| json!({"id": id, "object": "model", "type": "model"}))
        .collect();
    json_utf8(Json(json!({"object": "list", "data": data})))
}

/// 一覧を返す形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListShape {
    /// `{"object":"list","data":[…]}`。Claude Code と curl が読む形。
    Anthropic,
    /// `{"models":[…]}`。codex CLI が読む形 (DR-0025 追補)。
    Codex,
}

/// 名乗りから、この相手が読める形を選ぶ。
///
/// 受けた形を受け口が決める (DR-0025 §2) のと同じ理屈で、**何を返すかは
/// 受け口が名乗りを見て決める**。codex CLI へ Anthropic 形式を返すと
/// `missing field models` で一覧の更新に失敗する (実測 2026-09-07)。
fn list_shape(headers: &HeaderMap) -> ListShape {
    // codex CLI は `originator` を必ず送る (既定 `codex_cli_rs`、`codex exec` は
    // `codex_exec`)。別の名を名乗らせる口もあるので User-Agent も見る —
    // こちらも `<originator>/<version> …` の形で始まる。
    let named_codex = [headers.get("originator"), headers.get(header::USER_AGENT)]
        .into_iter()
        .flatten()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            let name = value.split('/').next().unwrap_or_default().trim();
            name.to_ascii_lowercase().starts_with("codex")
        });

    if named_codex {
        ListShape::Codex
    } else {
        ListShape::Anthropic
    }
}

/// 相手が名乗った版。名乗らなければ gateway 自身の版。
///
/// 名乗らない相手に代わりの版を作らないのは、**古い版として扱われて空の
/// 一覧が返る**ほうが、勝手に新しい版を騙って未知のモデルを見せるより
/// 直せる形だから。
fn client_version(query: Option<&str>) -> String {
    query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "client_version")
        .map(|(_, value)| value.to_owned())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

fn unknown_namespace(name: &str, known: &[String]) -> Response {
    client_error(
        name,
        StatusCode::NOT_FOUND,
        &format!(
            "namespace `{name}` is not configured. Available: {}",
            known.join(", ")
        ),
    )
}

/// トークンを検査して、通さないなら返す応答を作る。
///
/// `auth_token` を書いていない namespace は検査せずに通す (DR-0006)。手前で
/// 境界を引く運用では、ここで二重に認証を求める意味がない。
fn rejection(ns: &Namespace, name: &str, headers: &HeaderMap) -> Option<Response> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    denied(name, &ns.auth.verify(name, presented))
}

/// 認証の結果が「通さない」なら返す応答。
///
/// `jwt` 方式で通らなかった理由はログにだけ残し、応答では区別しない (kid の
/// 有無や期限切れを外から探らせない)。
fn denied(name: &str, verdict: &Authorization) -> Option<Response> {
    match verdict {
        Authorization::Accepted(_) | Authorization::Open => None,
        Authorization::WrongToken => Some(refused(
            name,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            &format!("namespace `{name}` has the wrong token"),
        )),
        Authorization::Rejected(reason) => {
            warn!(ns = %name, reason = %reason, "refused a namespace token");
            let mut response = refused(
                name,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                &format!("namespace `{name}` did not accept the token"),
            );
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Bearer error=\"invalid_token\""),
            );
            Some(response)
        }
    }
}

fn collect_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_owned(), v.to_owned()))
        })
        .collect()
}

/// gateway の失敗をクライアントへ返す形にする。
///
/// Anthropic のエラー形式に合わせる。クライアントはこの形を読める。
fn error_response(ns: &str, e: &Error) -> Response {
    let (status, kind) = match e {
        Error::UnknownModel(_) | Error::UnsupportedRequestShape { .. } => {
            (StatusCode::NOT_FOUND, "not_found_error")
        }
        Error::AllUpstreamsFailed { .. } | Error::UpstreamUnreachable { .. } => {
            (StatusCode::SERVICE_UNAVAILABLE, "api_error")
        }
        // 上流は応えたが、中身が使えなかった。
        Error::UpstreamResponse { .. } => (StatusCode::BAD_GATEWAY, "api_error"),
        Error::Credential { .. } | Error::Refresh { .. } => {
            (StatusCode::UNAUTHORIZED, "authentication_error")
        }
        // request 本文の問題。
        Error::Json(_) | Error::UntranslatableRequest(_) => {
            (StatusCode::BAD_REQUEST, "invalid_request_error")
        }
        // 設定の誤りと gateway 自身の失敗は、クライアントには直せない。
        Error::Config(_) | Error::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "api_error"),
    };

    // 何が起きたかは全部書く。個人利用の proxy なので、隠すより
    // 原因が分かるほうが役に立つ。token は元から文言に含めていない。
    let message = match e {
        Error::AllUpstreamsFailed { model, attempts } => {
            let detail: Vec<String> = attempts.iter().map(ToString::to_string).collect();
            format!(
                "all routes for model `{model}` failed: {}",
                detail.join(" / ")
            )
        }
        other => other.to_string(),
    };

    refused(ns, status, kind, &message)
}

/// 入口で断るときの応答。`invalid_request_error` で返す。
fn client_error(ns: &str, status: StatusCode, message: &str) -> Response {
    refused(ns, status, "invalid_request_error", message)
}

/// クライアントへ返す失敗を組み立てて、断ったことを 1 行残す。
///
/// ログをここに置くのは、経路を試す前に確定する失敗が転送のログに何も
/// 残さないから。upstream へ行かないので経路切替も全滅も記録されず、404 や
/// 401 の原因は再現手順を踏むまで分からない (実際に、namespace の filter で
/// 外したモデルへの 404 をログから追えなかった)。
fn refused(ns: &str, status: StatusCode, kind: &str, message: &str) -> Response {
    let status_code = status.as_u16();
    if status.is_server_error() {
        error!(%ns, status = status_code, %message, "cannot process the request");
    } else {
        warn!(%ns, status = status_code, %message, "refused the request");
    }
    error_body(status, kind, message)
}

/// Anthropic のエラー形式の応答 (ログは残さない)。
fn error_body(status: StatusCode, kind: &str, message: &str) -> Response {
    json_utf8((
        status,
        Json(json!({
            "type": "error",
            "error": {"type": kind, "message": message},
        })),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use llm_gateway::credential::{
        CredentialId, OauthTokens, Payload, Persistence, StoredCredential,
    };
    use std::net::SocketAddr;
    use std::sync::{Mutex, OnceLock};
    use tokio::net::TcpListener;

    pub(crate) struct StaticStore;

    impl Persistence for StaticStore {
        type Value = StoredCredential;
        /// 置き場を共有する相手がいないので、締め出すものが無い。
        type Guard = ();

        fn load(&self, _id: &CredentialId) -> gateway_core::Result<StoredCredential> {
            Ok(StoredCredential::new(Payload::ClaudeOauth(OauthTokens {
                access_token: "tok".into(),
                refresh_token: "rt".into(),
                // 十分先。更新に入らせない。
                expired: "2099-01-01T00:00:00Z".into(),
                email: "a@b.c".into(),
                extra: Default::default(),
            })))
        }
        fn reload(&self, _guard: &()) -> gateway_core::Result<StoredCredential> {
            self.load(&CredentialId::new("c"))
        }
        fn store(&self, _guard: &(), _v: &StoredCredential) -> gateway_core::Result<()> {
            Ok(())
        }
        fn list(&self) -> gateway_core::Result<Vec<CredentialId>> {
            Ok(vec![])
        }
        fn lock(&self, _id: &CredentialId) -> gateway_core::Result<Self::Guard> {
            Ok(())
        }
        /// 版を持たない。中身が動かないので控えを疑う理由が無い。
        fn version(&self, _id: &CredentialId) -> Option<u64> {
            None
        }
    }

    /// 受け取ったリクエストを覚えておく試験用 upstream。
    /// 受け取った要求をそのまま覚えておく upstream。
    ///
    /// 何が漏れて**いない**かを見るのに使う。「送っていないはず」を確かめるには、
    /// 実際に届いたバイト列を読む以外にない。
    pub(crate) async fn recording_upstream() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let recorder = Arc::clone(&recorder);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let read = sock.read(&mut buf).await.unwrap_or(0);

                    // 一覧の問い合わせ (discovery) にも答える。答えないと、
                    // モデルを聞きに行く型の credential で経路が立たない。
                    let seen_request = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let body = if seen_request.starts_with("GET /v1/models") {
                        r#"{"data":[{"id":"m","created_at":"2026-07-24T00:00:00Z"}]}"#
                    } else {
                        r#"{"type":"message","content":[]}"#
                    };
                    recorder.lock().unwrap().push(seen_request);

                    let head = format!(
                        "HTTP/1.1 200 X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        (format!("http://{addr}"), seen)
    }

    pub(crate) async fn fake_upstream(
        respond: impl Fn() -> (u16, String, Vec<(String, String)>) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let respond = Arc::new(respond);

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    let (status, body, extra) = respond();
                    let mut head =
                        format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n", body.len());
                    for (k, v) in extra {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("connection: close\r\n\r\n");
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });

        format!("http://{addr}")
    }

    /// 途中で切れる upstream。
    ///
    /// 宣言した長さより短い本文を書いて、そのまま閉じる。SSE の中継中に
    /// upstream が落ちたときと同じ形 (ヘッダは通り、本文が終わらない)。
    async fn truncating_upstream(head: &'static str, declared: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            format!(
                                "HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\n\
content-length: {declared}\r\n\r\n{head}"
                            )
                            .as_bytes(),
                        )
                        .await;
                    let _ = sock.flush().await;
                    // 残りを書かずに閉じる。
                });
            }
        });

        format!("http://{addr}")
    }

    /// 試験中のログを集める先。
    ///
    /// 記録するのはクライアントへ本文を流す側 (別のタスク) なので、
    /// スレッドローカルでは捕まえられない。プロセスに 1 つだけ差し込む。
    pub(crate) fn captured_logs() -> &'static Mutex<Vec<u8>> {
        static LOGS: OnceLock<&'static Mutex<Vec<u8>>> = OnceLock::new();
        LOGS.get_or_init(|| {
            let logs: &'static Mutex<Vec<u8>> = Box::leak(Box::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(Sink(logs))
                .with_ansi(false)
                .without_time()
                .finish();
            // 既に誰かが差し込んでいても構わない (その場合は集まらないだけ)。
            let _ = tracing::subscriber::set_global_default(subscriber);
            logs
        })
    }

    #[derive(Clone)]
    struct Sink(&'static Mutex<Vec<u8>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// 試験で名乗るトークン。
    pub(crate) const TOKEN: &str = "test-token";

    /// 認証を書いた `[ns.default]` を足して立てる。
    ///
    /// 認証の有無そのものを見る試験と分けるため、認証以外を
    /// 見る試験でも既定 namespace には token が要る。名乗る側は [`authed`]。
    pub(crate) async fn serve_with_default_ns(config_toml: &str) -> String {
        serve(&format!(
            "{config_toml}\n[ns.default]\nauth_token = \"{TOKEN}\"\n"
        ))
        .await
    }

    /// トークンを名乗る。
    pub(crate) fn authed(builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        builder.bearer_auth(TOKEN)
    }

    /// gateway を立てて、その待ち受け先を返す。
    pub(crate) async fn serve(config_toml: &str) -> String {
        serve_inner(config_toml, None).await
    }

    /// 前回落とした分を読み戻してから立てる (再起動に相当)。
    ///
    /// 読み戻しは置き場を読むので、`[stats] dir` を試験用の置き場に向けた
    /// 設定でだけ使う。既定のままだと利用者の実データを読む。
    pub(crate) async fn serve_restored(config_toml: &str, now: i64) -> String {
        serve_inner(config_toml, Some(now)).await
    }

    async fn serve_inner(config_toml: &str, restore_at: Option<i64>) -> String {
        let config: llm_gateway::Config = toml::from_str(config_toml).unwrap();
        config.validate().unwrap();
        let gateway = Arc::new(Gateway::new(&config, crate::tests::StaticStore).unwrap());
        gateway.refresh_models().await;
        if let Some(now) = restore_at {
            gateway.restore(now).await;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(gateway).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        format!("http://{addr}")
    }

    /// 走っている本人の状態を返す。まだ何も落としていなくても欄は出る —
    /// 数えていることが分かるように (DR-0012)。
    #[tokio::test]
    async fn self_answers_the_version_and_zero_dropped_events() {
        let base = serve("[ns.default]\n").await;

        let answered: Value = reqwest::get(format!("{base}/llm-gateway/self"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let boot = answered["boot"].as_i64().expect("boot is a Unix ms number");
        assert_eq!(
            answered,
            json!({"version": env!("CARGO_PKG_VERSION"), "boot": boot, "events": {"dropped": 0}})
        );
    }

    /// SSE の `id:` は通し番号で、中身の `seq` と揃う。`boot` は `/self` と同じ値。
    #[tokio::test]
    async fn the_sse_id_is_the_number_and_the_boot_matches_self() {
        let config: llm_gateway::Config = toml::from_str("[ns.default]\n").unwrap();
        let gateway = Arc::new(Gateway::new(&config, crate::tests::StaticStore).unwrap());
        let events = Arc::clone(gateway.events());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(gateway).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let mut watching = reqwest::get(format!("{base}/llm-gateway/events"))
            .await
            .unwrap();
        while events.watchers() == 0 {
            tokio::task::yield_now().await;
        }
        for n in 0..2 {
            events.publish(llm_gateway::events::CacheExpired::new(
                1_785_600_000_000,
                "s-1",
                "2cf24dba",
                &format!("n-{n}"),
            ));
        }
        let mut text = String::new();
        while text.matches("data:").count() < 2 {
            let chunk = watching.chunk().await.unwrap().expect("still streaming");
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        let answered: Value = reqwest::get(format!("{base}/llm-gateway/self"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let mut id = None;
        let mut seen = Vec::new();
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("id:") {
                id = Some(value.trim().parse::<u64>().unwrap());
            } else if let Some(data) = line.strip_prefix("data:") {
                let data: Value = serde_json::from_str(data.trim()).unwrap();
                assert_eq!(Some(data["seq"].as_u64().unwrap()), id, "{text}");
                assert_eq!(data["boot"], answered["boot"], "{text}");
                seen.push(id.take().unwrap());
            }
        }
        assert_eq!(seen, [1, 2]);
    }

    /// 追いつけない見る側の分を落としたら、落とした数が `/self` に積もる。
    #[tokio::test]
    async fn events_a_slow_watcher_missed_are_counted() {
        let config: llm_gateway::Config = toml::from_str("[ns.default]\n").unwrap();
        let gateway = Arc::new(Gateway::new(&config, crate::tests::StaticStore).unwrap());
        let events = Arc::clone(gateway.events());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(gateway).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let mut watching = reqwest::get(format!("{base}/llm-gateway/events"))
            .await
            .unwrap();
        // 見る側が 1 件も読まないうちに、溜められる数を超えて流す。
        for n in 0..1000 {
            events.publish(llm_gateway::events::CacheExpired::new(
                1_785_600_000_000,
                "s-1",
                "2cf24dba",
                &format!("n-{n}"),
            ));
        }
        // 読みに行った時点で、溢れた分が落ちたと分かる。
        watching
            .chunk()
            .await
            .unwrap()
            .expect("the rest still arrives");

        let answered: Value = reqwest::get(format!("{base}/llm-gateway/self"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let dropped = answered["events"]["dropped"].as_u64().unwrap();
        assert!(dropped > 0, "nothing was counted as dropped: {answered}");
    }

    /// 止める頼みは受け取って、その会話の控えを落とす (DR-0024 §2 の pause API)。
    ///
    /// 兄弟へ渡す経路は持たない。控えの置き場は共有しているので、落とした
    /// 時点で相手からも消える (DR-0027 決定 3)。
    #[tokio::test]
    async fn a_pause_is_accepted_for_one_conversation() {
        let base = serve("[ns.default]\n").await;

        let answered: Value = reqwest::Client::new()
            .post(format!("{base}/llm-gateway/keepalive/pause"))
            .json(&json!({"session_id": "s-1"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answered, json!({"session_id": "s-1", "paused": true}));
    }

    pub(crate) fn request_body() -> Value {
        json!({
            "model": "m",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hi"}],
        })
    }

    /// gateway を立てて、待ち受け先と gateway そのものを返す (一時ダンプを
    /// 始めるのに要る)。
    async fn serve_keeping(config_toml: &str) -> (String, Arc<Gateway<StaticStore>>) {
        let config: llm_gateway::Config = toml::from_str(config_toml).unwrap();
        config.validate().unwrap();
        let gateway = Arc::new(Gateway::new(&config, crate::tests::StaticStore).unwrap());
        gateway.refresh_models().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serving = Arc::clone(&gateway);
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(serving).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        (format!("http://{addr}"), gateway)
    }

    /// 一時ダンプを試す gateway。`[stats] dir` を `stats` に向け、
    /// `ns.default` は token 付き・display を書き換える。
    async fn dumping_gateway(
        stats: &std::path::Path,
        upstream: &str,
    ) -> (String, Arc<Gateway<StaticStore>>) {
        serve_keeping(&format!(
            r#"
[stats]
dir = {stats:?}

[dump]
fs_min_free = 0

[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[ns.default]
auth_token = "{TOKEN}"
thinking_display = "summarized"

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await
    }

    fn start_dump(gateway: &Gateway<StaticStore>) -> llm_gateway::dump::Started {
        gateway
            .dumps()
            .start(
                &llm_gateway::dump::Start {
                    unit: "u",
                    ns: "default",
                    ..llm_gateway::dump::Start::default()
                },
                &gateway.dump_config(),
                now_unix_ms(),
            )
            .unwrap()
    }

    /// 系列を止めて、書き手が書き終えた `index.jsonl` を読む。
    fn stopped_events(
        gateway: &Gateway<StaticStore>,
        started: &llm_gateway::dump::Started,
    ) -> Vec<Value> {
        gateway
            .dumps()
            .stop("u", &started.dump_id, now_unix_ms())
            .unwrap();
        std::fs::read_to_string(std::path::Path::new(&started.dump_dir).join("index.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn event<'a>(events: &'a [Value], name: &str) -> Option<&'a Value> {
        events.iter().find(|e| e["event"] == name)
    }

    /// 本文を覗く口はダンプ 1 つで、`/llm-gateway/tap` は持たない (DR-0038 決定 13)。
    #[tokio::test]
    async fn there_is_no_tap() {
        let base = serve("[ns.default]\n").await;
        let response = reqwest::get(format!("{base}/llm-gateway/tap"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// 動いている系列には、受けた形の request (gateway が display を書き換える前) と
    /// upstream が返したバイト列が、メタ json と body に分かれて残る。認証系の
    /// ヘッダは落とす。動いている間は `/self` にも出る (DR-0038 決定 9・11)。
    #[tokio::test]
    async fn a_running_dump_writes_what_was_received_and_what_came_back() {
        let response_body = r#"{"type":"message","content":[]}"#;
        let upstream = fake_upstream(move || {
            (
                200,
                response_body.to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
            )
        })
        .await;
        let stats = tempfile::TempDir::new().unwrap();
        let (base, gateway) = dumping_gateway(stats.path(), &upstream).await;
        let started = start_dump(&gateway);

        let mut sent = request_body();
        sent["thinking"] = json!({"type": "enabled", "budget_tokens": 1024});
        let raw = serde_json::to_vec(&sent).unwrap();
        let forwarded = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .header("content-type", "application/json")
                .header("anthropic-beta", "b-1")
                .header("x-api-key", "secret-key")
                .body(raw.clone()),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(forwarded.status(), StatusCode::OK);
        assert_eq!(forwarded.text().await.unwrap(), response_body);

        let answered: Value = reqwest::get(format!("{base}/llm-gateway/self"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answered["dump"][0]["dump_id"], started.dump_id.as_str());
        assert_eq!(answered["dump"][0]["expires_at"], started.expires_at);
        assert!(answered["dump"][0].get("dump_dir").is_none(), "{answered}");

        let events = stopped_events(&gateway, &started);
        let first = event(&events, "request_headers").unwrap();
        let stem = format!("{}-{}", first["ts"], first["seq"]);
        assert_eq!(first["request_file"], format!("{stem}.request.json"));
        assert_eq!(
            event(&events, "request_body_end").unwrap()["bytes"],
            raw.len()
        );
        assert_eq!(event(&events, "upstream_headers").unwrap()["status"], 200);
        assert_eq!(
            event(&events, "upstream_body_end").unwrap()["bytes"],
            response_body.len()
        );
        assert_eq!(
            event(&events, "response_headers_sent").unwrap()["adopted"],
            1
        );
        assert_eq!(events.last().unwrap()["event"], "stop");

        let dir = std::path::Path::new(&started.dump_dir);
        // gateway が display を書き換える前の、受けた本文そのもの。
        assert_eq!(
            std::fs::read(dir.join(format!("{stem}.request.body"))).unwrap(),
            raw
        );
        let request: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{stem}.request.json"))).unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = request["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"anthropic-beta"), "{names:?}");
        assert!(
            !names.contains(&"authorization") && !names.contains(&"x-api-key"),
            "{names:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("{stem}.1.response.body"))).unwrap(),
            response_body
        );
        let response: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{stem}.1.response.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(response["route"], "a");
        assert_eq!(
            response["request_rewrites"]["thinking_display"], "summarized",
            "{response}"
        );

        let answered: Value = reqwest::get(format!("{base}/llm-gateway/self"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(answered.get("dump").is_none(), "{answered}");
    }

    /// gateway が自分で組んだエラーを返した 1 本は、upstream の行を持たず
    /// `adopted: null` で残る。
    #[tokio::test]
    async fn a_request_the_gateway_refused_has_no_upstream_attempt() {
        let upstream = fake_upstream(|| (200, r#"{"type":"message"}"#.to_owned(), vec![])).await;
        let stats = tempfile::TempDir::new().unwrap();
        let (base, gateway) = dumping_gateway(stats.path(), &upstream).await;
        let started = start_dump(&gateway);

        let mut unknown = request_body();
        unknown["model"] = json!("nowhere");
        let refused = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&unknown),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(refused.status(), StatusCode::NOT_FOUND);

        let events = stopped_events(&gateway, &started);
        assert_eq!(
            event(&events, "request_body_end").unwrap()["model"],
            "nowhere"
        );
        assert!(event(&events, "upstream_headers").is_none());
        assert_eq!(
            event(&events, "response_headers_sent").unwrap()["adopted"],
            Value::Null
        );
    }

    /// JSON として読めない本文も、ns 認証を通っていれば受けたまま残す。
    /// `request_body_end` に理由が付き、gateway が組んだ 400 は `adopted: null`
    /// (DR-0038 決定 9)。
    #[tokio::test]
    async fn an_unreadable_body_is_kept_as_received() {
        let upstream = fake_upstream(|| (200, r#"{"type":"message"}"#.to_owned(), vec![])).await;
        let stats = tempfile::TempDir::new().unwrap();
        let (base, gateway) = dumping_gateway(stats.path(), &upstream).await;
        let started = start_dump(&gateway);

        let broken = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .header("content-type", "application/json")
                .body("{\"model\": "),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(broken.status(), StatusCode::BAD_REQUEST);

        let events = stopped_events(&gateway, &started);
        let names: Vec<&str> = events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "start",
                "request_headers",
                "request_body_end",
                "response_headers_sent",
                "stop"
            ]
        );
        assert_eq!(events[2]["error"], "invalid_json");
        assert_eq!(events[3]["adopted"], Value::Null);
        let stem = format!("{}-{}", events[1]["ts"], events[1]["seq"]);
        let dir = std::path::Path::new(&started.dump_dir);
        assert_eq!(
            std::fs::read(dir.join(format!("{stem}.request.body"))).unwrap(),
            b"{\"model\": "
        );
    }

    /// ns 認証に断られた 1 本は書かない (受けたのは gateway の外の誰か)。
    #[tokio::test]
    async fn nothing_is_written_for_a_request_with_a_bad_token() {
        let upstream = fake_upstream(|| (200, r#"{"type":"message"}"#.to_owned(), vec![])).await;
        let stats = tempfile::TempDir::new().unwrap();
        let (base, gateway) = dumping_gateway(stats.path(), &upstream).await;
        let started = start_dump(&gateway);

        let denied = reqwest::Client::new()
            .post(format!("{base}/v1/messages"))
            .bearer_auth("wrong")
            .json(&request_body())
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let events = stopped_events(&gateway, &started);
        let names: Vec<&str> = events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["start", "stop"]);
    }

    /// 転送のたびに、見ている人へ 1 通流れる。
    ///
    /// 5 分の残りを数えるのはこの時刻から。SSE の形 (event / data の 2 行) と
    /// 中身の欄が、見る側の契約になる (DR-0012)。
    #[tokio::test]
    async fn a_forward_is_announced_to_watchers() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"type":"message","content":[]}"#.to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        // 先に見始める。応答のヘッダが返った時点で、もう見る側に回っている。
        let mut watching = reqwest::Client::new()
            .get(format!("{base}/llm-gateway/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(watching.status(), 200);
        assert_eq!(
            watching.headers().get("content-type").unwrap(),
            "text/event-stream",
            "returns in a shape readable as SSE"
        );
        assert_eq!(
            watching
                .headers()
                .get("access-control-allow-origin")
                .unwrap(),
            "*",
            "can be opened directly from a browser to watch"
        );

        // system を積んだ本文。系列の識別子はこの先頭ブロックから作る。
        let mut body = request_body();
        body["system"] = json!([
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.0.1"},
            {"type": "text", "text": "gitStatus: branch main, clean"},
        ]);

        let forwarded = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .header("X-Claude-Code-Session-Id", "s-1")
                .json(&body),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(forwarded.status(), 200);

        let chunk = watching
            .chunk()
            .await
            .unwrap()
            .expect("one delivery arrives");
        let text = String::from_utf8(chunk.to_vec()).unwrap();

        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_else(|| panic!("no `{name}` line:\n{text}"))
        };
        assert_eq!(field("event: "), "request");
        let event: Value = serde_json::from_str(field("data: ")).unwrap();
        assert_eq!(
            field("id: "),
            event["seq"].to_string(),
            "the SSE id is the seq"
        );

        assert_eq!(event["session_id"], "s-1", "the conversation is known");
        assert_eq!(event["ns"], "default");
        assert_eq!(event["model"], "m");
        assert_eq!(event["credential"], "a");
        assert_eq!(event["status"], 200);
        assert!(
            event["ts"].as_i64().unwrap() > 1_700_000_000_000,
            "the time is a single number, in milliseconds: {}",
            event["ts"]
        );
        assert!(
            event
                .as_object()
                .unwrap()
                .keys()
                .all(|key| !key.ends_with("_iso")),
            "and no field spells the same moment a second way: {event}"
        );
        let series = event["prefix"].as_str().expect("the series is known");
        assert_eq!(series.len(), 8, "a single short hex string: {series}");
        assert!(series.chars().all(|c| c.is_ascii_hexdigit()), "{series}");
    }

    /// 応答を流し切ったら、終わり方を載せた 2 通目が流れる (DR-0012)。
    ///
    /// 見る側 (ccmsg) はこの 1 通で「クライアントは入力待ちに戻った」と決める。
    #[tokio::test]
    async fn a_finished_response_is_announced_too() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"type":"message","stop_reason":"end_turn","content":[],"usage":{"input_tokens":10,"output_tokens":3}}"#
                    .to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let mut watching = reqwest::Client::new()
            .get(format!("{base}/llm-gateway/events"))
            .send()
            .await
            .unwrap();

        let forwarded = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .header("X-Claude-Code-Session-Id", "s-1")
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(forwarded.status(), 200);
        // 知らせが出るのは本文を流し切ったところ。読み切るまで待つ。
        forwarded.text().await.unwrap();

        let (kind, event) = next_notice(&mut watching, "response").await;
        assert_eq!(kind, "event: response");
        assert_eq!(event["type"], "response");
        assert_eq!(event["stop_reason"], "end_turn");
        assert_eq!(event["aborted"], false);
        assert_eq!(event["session_id"], "s-1");
        assert_eq!(event["ns"], "default");
        assert_eq!(event["model"], "m");
        assert_eq!(event["credential"], "a");
        assert_eq!(event["status"], 200);
        assert!(
            event["request_ts"].as_i64().unwrap() > 1_700_000_000_000,
            "it points back at the request notice: {}",
            event["request_ts"]
        );
        assert!(event["ts"].as_i64().unwrap() >= event["request_ts"].as_i64().unwrap());
    }

    /// トークンを数える口には、閉じた知らせを出さない (DR-0012)。
    ///
    /// 転送ではあっても会話ではないので、出すと見る側が「入力待ちに戻った」と
    /// 誤って読む。`request` の知らせのほうは変わらず流れる。
    #[tokio::test]
    async fn counting_tokens_announces_no_completion() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"input_tokens":1234}"#.to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let mut watching = reqwest::Client::new()
            .get(format!("{base}/llm-gateway/events"))
            .send()
            .await
            .unwrap();

        let counted = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages/count_tokens"))
                .header("X-Claude-Code-Session-Id", "s-1")
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(counted.status(), 200);
        counted.text().await.unwrap();

        // 送り始めの知らせは来る。その後に閉じた知らせは続かない。
        let (kind, _) = next_notice(&mut watching, "request").await;
        assert_eq!(kind, "event: request");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                next_notice(&mut watching, "response"),
            )
            .await
            .is_err(),
            "counting tokens is a forward, not a turn"
        );
    }

    /// 名前の付いた知らせが来るまで読み進める。
    async fn next_notice(watching: &mut reqwest::Response, name: &str) -> (String, Value) {
        let wanted = format!("event: {name}");
        let mut seen = String::new();
        while let Some(chunk) = watching.chunk().await.unwrap() {
            seen.push_str(std::str::from_utf8(&chunk).unwrap());
            for notice in seen.split("\n\n") {
                let mut lines = notice.lines();
                let Some(kind) = lines.next() else {
                    continue;
                };
                let Some(data) = lines.find_map(|line| line.strip_prefix("data: ")) else {
                    continue;
                };
                if kind == wanted {
                    return (kind.to_owned(), serde_json::from_str(data).unwrap());
                }
            }
        }
        panic!("no `{wanted}` arrived; what came through was:\n{seen}");
    }

    /// 会話を名乗らないクライアント (curl 等) の分も流す。
    #[tokio::test]
    async fn a_request_without_a_session_is_still_announced() {
        let upstream = fake_upstream(|| {
            (
                429,
                r#"{"type":"error","error":{"message":"nope"}}"#.to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let mut watching = reqwest::Client::new()
            .get(format!("{base}/llm-gateway/events"))
            .send()
            .await
            .unwrap();

        let refused = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(refused.status(), 429);

        let chunk = watching
            .chunk()
            .await
            .unwrap()
            .expect("a denial is streamed too");
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("a data line");
        let event: Value = serde_json::from_str(data).unwrap();

        assert!(event["session_id"].is_null(), "null when not identified");
        assert_eq!(event["status"], 429, "the denial is reported too");
        assert!(
            event.get("prefix").is_none(),
            "no system prompt was attached, so the series is unknown"
        );
    }

    /// 設定された namespace では、クライアントが指定した思考形式を保ちつつ
    /// 表示方法だけを namespace の方針で上書きする。
    #[test]
    fn configured_display_overrides_existing_thinking_object() {
        let mut body = json!({
            "model": "m",
            "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 1024, "display": "omitted"},
        });

        apply_thinking_display(
            &mut body,
            Some(llm_gateway::config::ThinkingDisplay::Summarized),
        );

        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 1024, "display": "summarized"}),
            "a client setting other than display is preserved"
        );
    }

    /// 思考指定が無い request には注入しない。thinking がデフォルト off /
    /// adaptive 非対応のモデルで挙動やコストを勝手に変えないため。
    #[test]
    fn configured_display_does_not_inject_when_thinking_absent() {
        for display in [
            llm_gateway::config::ThinkingDisplay::Summarized,
            llm_gateway::config::ThinkingDisplay::Omitted,
        ] {
            let original = json!({"model": "m", "messages": []});
            let mut body = original.clone();

            apply_thinking_display(&mut body, Some(display));

            assert_eq!(body, original);
        }
    }

    /// assistant prefill (末尾 assistant) は thinking と全面非互換のため、
    /// thinking の有無を問わず request 全体を変えない。
    #[test]
    fn assistant_prefill_leaves_request_unchanged() {
        for thinking in [
            None,
            Some(json!({"type": "enabled", "budget_tokens": 1024})),
        ] {
            let mut original = json!({
                "model": "m",
                "messages": [
                    {"role": "user", "content": "classify this"},
                    {"role": "assistant", "content": "{\"answer\":"},
                ],
            });
            if let Some(thinking) = thinking {
                original["thinking"] = thinking;
            }
            let mut body = original.clone();

            apply_thinking_display(
                &mut body,
                Some(llm_gateway::config::ThinkingDisplay::Summarized),
            );

            assert_eq!(body, original);
        }
    }

    /// forced tool choice は実運用の接続先で thinking と同時指定すると 400 になる。
    /// `any` / `tool` のどちらも、thinking の有無を問わず request 全体を変えない。
    #[test]
    fn forced_tool_choice_leaves_request_unchanged() {
        for tool_choice in [
            json!({"type": "any"}),
            json!({"type": "tool", "name": "classify"}),
        ] {
            for thinking in [
                None,
                Some(json!({"type": "enabled", "budget_tokens": 1024})),
            ] {
                let mut original = json!({
                    "model": "m",
                    "messages": [],
                    "tool_choice": tool_choice,
                });
                if let Some(thinking) = thinking {
                    original["thinking"] = thinking;
                }
                let mut body = original.clone();

                apply_thinking_display(
                    &mut body,
                    Some(llm_gateway::config::ThinkingDisplay::Summarized),
                );

                assert_eq!(body, original);
            }
        }
    }

    /// `auto` / `none` / 未指定は tool use を強制しないため、通常の表示方針を
    /// 適用する。tool_choice の値自体は保持する。
    #[test]
    fn non_forced_tool_choice_applies_display() {
        for tool_choice in [
            None,
            Some(json!({"type": "auto"})),
            Some(json!({"type": "none"})),
        ] {
            let mut body = json!({
                "model": "m",
                "messages": [],
                "thinking": {"type": "enabled", "budget_tokens": 1024},
            });
            if let Some(tool_choice) = tool_choice.clone() {
                body["tool_choice"] = tool_choice;
            }

            apply_thinking_display(
                &mut body,
                Some(llm_gateway::config::ThinkingDisplay::Summarized),
            );

            assert_eq!(
                body["thinking"],
                json!({"type": "enabled", "budget_tokens": 1024, "display": "summarized"})
            );
            assert_eq!(body.get("tool_choice"), tool_choice.as_ref());
        }
    }

    /// `display` は disabled thinking では API 上無効なので、クライアントが
    /// 明示的に思考を止めた request は一切変えない。
    #[test]
    fn disabled_thinking_leaves_request_unchanged() {
        let original = json!({
            "model": "m",
            "messages": [],
            "thinking": {"type": "disabled"},
        });
        let mut body = original.clone();

        apply_thinking_display(
            &mut body,
            Some(llm_gateway::config::ThinkingDisplay::Summarized),
        );

        assert_eq!(body, original);
    }

    /// `between_tools` は `type` 以外の欄を受け付けない thinking の指定で、公式の
    /// docs は `display`・`budget_tokens`・`block_binding` を並べると 400 になると
    /// している。namespace が表示方針を持っていても (稼働中の namespace は
    /// `summarized` を書いている)、`display` を足すとその 1 本が 400 で落ちるので、
    /// どの表示方針でも request を一切変えない。`disabled` と同じく、クライアントが
    /// 選んだ thinking の形をそのまま送る側に倒す。
    #[test]
    fn between_tools_thinking_leaves_request_unchanged() {
        for display in [
            llm_gateway::config::ThinkingDisplay::Summarized,
            llm_gateway::config::ThinkingDisplay::Omitted,
        ] {
            let original = json!({
                "model": "claude-sonnet-5-5",
                "messages": [{"role": "user", "content": "hi"}],
                "thinking": {"type": "between_tools"},
            });
            let mut body = original.clone();

            apply_thinking_display(&mut body, Some(display));

            assert_eq!(body, original, "{display:?}");
        }
    }

    /// namespace が表示方針を持たなければ、透過 proxy の既定として request の
    /// JSON 値を一切変えない。thinking の有無の両方で同じ契約になる。
    #[test]
    fn unconfigured_display_leaves_request_unchanged() {
        for original in [
            json!({"model": "m", "messages": []}),
            json!({
                "model": "m",
                "messages": [],
                "thinking": {"type": "enabled", "display": "omitted"},
            }),
        ] {
            let mut body = original.clone();

            apply_thinking_display(&mut body, None);

            assert_eq!(body, original);
        }
    }

    /// namespace の表示方針は、認証と namespace 解決を通った実際の Messages
    /// ingress で適用し、provider 変換へ渡す正規形に載せる。
    #[tokio::test]
    async fn configured_display_reaches_upstream_through_messages_ingress() {
        let (upstream, seen) = recording_upstream().await;
        let base = serve(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[ns.default]
auth_token = "{TOKEN}"
thinking_display = "summarized"

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let mut with_thinking = request_body();
        with_thinking["thinking"] = json!({"type": "enabled", "budget_tokens": 1024});
        let response = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&with_thinking),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(response.status(), 200);

        let requests = seen.lock().unwrap();
        let request = requests
            .iter()
            .find(|request| request.starts_with("POST /v1/messages"))
            .expect("the Messages request reaches upstream");
        let (_, raw_body) = request
            .split_once("\r\n\r\n")
            .expect("the HTTP header and body are split");
        let body: Value = serde_json::from_str(raw_body).expect("the upstream body is JSON");
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 1024, "display": "summarized"})
        );
    }

    #[tokio::test]
    async fn forwards_and_returns_upstream_response() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"type":"message","content":[{"type":"text","text":"ok"}]}"#.to_owned(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json",
            "carries over the upstream headers"
        );
        assert!(resp.text().await.unwrap().contains("ok"));
    }

    /// Responses 形式の受け口は生えているが、運べる経路が無ければ 404 (DR-0025)。
    ///
    /// 口が無い (405 / 404 not_found の既定文) のと、口はあるが経路が無いのは
    /// 別の話。後者は文言で見分けが付かないと、設定を直すのか受け口を変えるのか
    /// が分からない。
    #[tokio::test]
    async fn a_responses_request_without_a_capable_route_is_a_readable_404() {
        let upstream = fake_upstream(|| (200, "{}".to_owned(), vec![])).await;
        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/responses"))
                .json(&serde_json::json!({"model": "m", "input": []})),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 404);
        let body = resp.text().await.unwrap();
        assert!(body.contains("responses"), "{body}");
        assert!(body.contains("`m`"), "{body}");
    }

    /// SSE がそのまま流れる。イベントの形を崩さない。
    #[tokio::test]
    async fn streams_sse_through() {
        let sse = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        let upstream = fake_upstream(move || {
            (
                200,
                sse.to_owned(),
                vec![("content-type".into(), "text/event-stream".into())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({"model": "m", "stream": true, "messages": []})),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        assert_eq!(
            resp.text().await.unwrap(),
            sse,
            "not a single byte is changed"
        );
    }

    /// 中継の途中で upstream が切れたら、ログに残る。
    ///
    /// ヘッダを受け取った時点のログだけでは「最後まで届いたか」が分からない。
    /// 同じ番号 (req) の終了ログまで見て、初めて切り分けられる。
    #[tokio::test]
    async fn broken_stream_is_recorded() {
        let logs = captured_logs();

        // 100 バイトあると言って 20 バイト程度で閉じる。
        let upstream = truncating_upstream(
            "event: message_start\ndata: {\"type\":\"message_start\"}\n",
            100,
        )
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({"model": "m", "stream": true, "messages": []})),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 200, "the headers pass through");

        // 本文はここで途切れる。クライアントが受け取り損ねた時点では、
        // 中継側は既に記録を終えている (記録してから先へ渡すため)。
        assert!(resp.text().await.is_err(), "the body never arrives in full");

        let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let broken = text
            .lines()
            .find(|l| l.contains("the transfer broke off"))
            .unwrap_or_else(|| panic!("no record of the interruption:\n{text}"));
        assert!(broken.contains("bytes="), "how far it streamed: {broken}");
        assert!(broken.contains("elapsed_ms="), "the elapsed time: {broken}");
        assert!(
            broken.contains("body_bytes="),
            "the size of the received body (cross-checked with the upstream access log): {broken}"
        );

        // span には番号の後ろに他の値も並ぶので、番号はそこで切る。
        let req = broken
            .split_once("req=")
            .and_then(|(_, rest)| rest.split([',', '}']).next())
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("no number was assigned: {broken}"));
        assert!(
            text.lines()
                .any(|l| l.contains("received upstream headers")
                    && l.contains(&format!("req={req}"))),
            "the start and end are paired by the same number (req={req}):\n{text}"
        );
    }

    /// 設定に無いモデルは 404。どのモデルか分かる文言にする。
    ///
    /// 断った記録も残す。upstream へ行かないので転送のログには何も出ず、
    /// 残さないと「なぜ 404 になったか」を再現手順を踏むまで追えない。
    #[tokio::test]
    async fn unknown_model_yields_404() {
        let logs = captured_logs();
        let base = serve_with_default_ns(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m", "claude-opus-5", "claude-fable-5"]

[[ns.default.routing]]
models = ["known"]
routes = ["a"]
"#,
        )
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({"model": "no-such-model", "messages": []})),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 404);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "not_found_error");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no-such-model"),
            "{body}"
        );

        let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let refused = text
            .lines()
            .find(|l| l.contains("refused the request") && l.contains("no-such-model"))
            .unwrap_or_else(|| panic!("no record of the denial:\n{text}"));
        assert!(refused.contains("ns=default"), "which namespace: {refused}");
        assert!(
            refused.contains("status=404"),
            "what was returned: {refused}"
        );
        assert!(refused.contains("req="), "which request: {refused}");
    }

    /// 経路が全滅したら 503。どこで何が起きたかを返す。
    #[tokio::test]
    async fn all_routes_down_yields_503_with_detail() {
        let down = fake_upstream(|| (503, "{}".to_owned(), vec![])).await;
        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{down}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 503);
        let body: Value = resp.json().await.unwrap();
        let msg = body["error"]["message"].as_str().unwrap();
        assert!(msg.contains('a'), "which route failed: {msg}");
        assert!(msg.contains("503"), "what happened: {msg}");
    }

    /// upstream の 4xx はそのまま返す (gateway が握り潰さない)。
    #[tokio::test]
    async fn upstream_client_error_is_passed_through() {
        let upstream = fake_upstream(|| {
            (
                400,
                r#"{"type":"error","error":{"message":"max_tokens is required"}}"#.to_owned(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 400);
        assert!(
            resp.text()
                .await
                .unwrap()
                .contains("max_tokens is required"),
            "passes the upstream explanation through as-is"
        );
    }

    #[tokio::test]
    async fn malformed_json_yields_400() {
        let base = serve_with_default_ns(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m", "claude-opus-5", "claude-fable-5"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
        )
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .header("content-type", "application/json")
                .body("{ not json"),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[tokio::test]
    async fn lists_models() {
        let base = serve_with_default_ns(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5", "claude-fable-5"]

[ns.default.aliases]
fable = "claude-fable-*"
opus = "claude-opus-*"
"#,
        )
        .await;

        let body: Value = authed(reqwest::Client::new().get(format!("{base}/v1/models")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert_eq!(body["object"], "list");
        let ids: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["claude-fable-5", "claude-opus-5", "fable", "opus"],
            "emits both the actual model name and the short name"
        );
    }

    /// count_tokens も同じ経路で捌く。パスは upstream へそのまま渡る。
    #[tokio::test]
    async fn count_tokens_is_routed_too() {
        let upstream = fake_upstream(|| (200, r#"{"input_tokens":42}"#.to_owned(), vec![])).await;
        let base = serve_with_default_ns(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages/count_tokens"))
                .json(&request_body()),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 200);
        assert!(resp.text().await.unwrap().contains("42"));
    }
}

#[cfg(test)]
mod usage_tests {
    use super::tests::{authed, fake_upstream, serve_restored, serve_with_default_ns};
    use super::*;
    use serde_json::json;

    /// 実測された unified ヘッダ (DR-0007 の表)。
    fn unified_headers() -> Vec<(String, String)> {
        vec![
            // 本文の読み手 (usage の抽出) は content-type で決まる。実機の応答は
            // 必ず載せてくるので、枠ヘッダの見本にも一緒に入れておく。
            ("content-type".into(), "application/json".into()),
            (
                "anthropic-ratelimit-unified-5h-utilization".into(),
                "0.71".into(),
            ),
            (
                "anthropic-ratelimit-unified-5h-reset".into(),
                "1785344400".into(),
            ),
            (
                "anthropic-ratelimit-unified-5h-status".into(),
                "allowed".into(),
            ),
            (
                "anthropic-ratelimit-unified-7d-utilization".into(),
                "0.3".into(),
            ),
            (
                "anthropic-ratelimit-unified-overage-disabled-reason".into(),
                "out_of_credits".into(),
            ),
        ]
    }

    async fn get(base: &str, path: &str) -> Value {
        reqwest::get(format!("{base}{path}"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn entry<'a>(report: &'a Value, name: &str) -> &'a Value {
        report["credentials"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not in the list: {report}"))
    }

    /// 前の起動で観測した分が、再起動しても一覧に出る (DR-0007)。
    ///
    /// 観測は通りすがりでしか起きないので、消えると次にその credential を
    /// 使うまで何も見えない。取得時刻も一緒に戻るので、古さは読み手が判断できる。
    #[tokio::test]
    async fn a_snapshot_observed_before_the_restart_is_still_listed() {
        use llm_gateway::credential::CredentialId;
        use llm_gateway::egress::Headers;
        use llm_gateway::preset::anthropic::AnthropicMetering;
        use llm_gateway::provider::Metering as _;
        use llm_gateway::quota::QuotaStore;

        let dir = tempfile::tempdir().unwrap();
        let listen = "127.0.0.1:11300";
        // 3 時間前に観測して落とした、前の起動の分。
        let observed_at_ms = (1_785_326_400 - 3 * 3600) * 1000;
        {
            let snapshot = AnthropicMetering
                .quota_snapshot(&Headers::new(unified_headers()), observed_at_ms)
                .expect("a limit is present");
            let usage = QuotaStore::new(dir.path(), listen);
            usage
                .observe(&CredentialId::new("claude-personal"), snapshot)
                .await;
            usage.save().await.unwrap();
        }

        let base = serve_restored(
            &format!(
                r#"
[server]
listen = "{listen}"

[stats]
dir = "{}"

[credentials.claude-personal]
type = "claude_oauth"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"
url = "https://upstream.invalid"
"#,
                dir.path().display()
            ),
            llm_gateway::credential::time::to_unix_secs(observed_at_ms),
        )
        .await;

        let c = entry(&get(&base, "/llm-gateway/usage").await, "claude-personal").clone();
        assert_eq!(
            c["support"], "observed",
            "does not revert to unobserved: {c}"
        );
        assert_eq!(c["snapshot"]["5h"]["utilization"], 0.71);
        assert_eq!(
            c["snapshot"]["observed_at"], observed_at_ms,
            "the fetch time stays as originally observed (not replaced by the reload time): {c}"
        );
    }

    /// 使ったことのない credential も、名前と理由付きで並ぶ。
    #[tokio::test]
    async fn lists_credentials_that_were_never_used() {
        let base = serve_with_default_ns(
            r#"
[credentials.bedrock]
type = "bedrock_api_key"

[routes.bedrock]
provider = "anthropic"
credential = "bedrock"
url = "https://bedrock.invalid/anthropic"

[routes.cpa]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]
"#,
        )
        .await;

        let report = get(&base, "/llm-gateway/usage").await;
        assert!(report["generated_at"].as_i64().unwrap() > 1_700_000_000);
        assert!(report.get("probe").is_none(), "not fired by default");

        let bedrock = entry(&report, "bedrock");
        assert_eq!(bedrock["type"], "bedrock_api_key");
        assert_eq!(bedrock["support"], "not_applicable");
        assert!(
            bedrock.get("note").is_none(),
            "the reason text is omitted: {bedrock}"
        );

        let cpa = entry(&report, "cpa");
        assert_eq!(cpa["support"], "upstream_dependent");
        assert!(cpa.get("note").is_none());
        assert!(
            cpa.get("snapshot").is_none(),
            "nothing is present when unobserved"
        );
    }

    /// 転送のついでに読んだ値が出る。追加の API コールは要らない。
    #[tokio::test]
    async fn a_forwarded_response_fills_the_snapshot() {
        // 同じ応答を一覧の問い合わせにも返す。転送の試験に要るのは
        // ヘッダだけなので、本文はモデル一覧の形にしておく。
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"data":[{"id":"m","created_at":"2026-07-24T00:00:00Z"}]}"#.to_owned(),
                unified_headers(),
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[credentials.claude-personal]
type = "claude_oauth"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"
url = "{upstream}"

[[ns.default.routing]]
models = ["m"]
routes = ["claude-personal"]
"#
        ))
        .await;

        let before = get(&base, "/llm-gateway/usage").await;
        assert_eq!(entry(&before, "claude-personal")["support"], "unobserved");

        authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({"model": "m", "max_tokens": 8, "messages": []})),
        )
        .send()
        .await
        .unwrap();

        let after = get(&base, "/llm-gateway/usage").await;
        let c = entry(&after, "claude-personal");
        assert_eq!(c["support"], "observed");

        crate::stats_tests::assert_times_are_milliseconds(&after, "usage");

        let s = &c["snapshot"];
        assert_eq!(s["5h"]["utilization"], 0.71);
        assert_eq!(s["5h"]["status"], "allowed");
        assert_eq!(s["5h"]["reset"], 1_785_344_400_000_i64);
        assert_eq!(s["7d"]["utilization"], 0.3);
        assert_eq!(s["overage"]["disabled_reason"], "out_of_credits");
        assert!(
            s["observed_at"].as_i64().unwrap() > 1_700_000_000_000,
            "shows when it was observed, in milliseconds: {s}"
        );
    }

    /// `?refresh=true` のときだけ投げに行く。消費した分を出力に残す。
    #[tokio::test]
    async fn refresh_probes_and_reports_what_it_spent() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"type":"message","usage":{"input_tokens":8,"output_tokens":1}}"#.to_owned(),
                unified_headers(),
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[credentials.claude-personal]
type = "claude_oauth"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"
url = "{upstream}"
"#
        ))
        .await;

        let report = get(&base, "/llm-gateway/usage?refresh=true").await;
        let probe = &report["probe"];
        assert_eq!(probe["requests"], 1);
        assert_eq!(probe["model"], "claude-haiku-4-5-20251001");
        assert_eq!(probe["input_tokens"], 8, "what the probe itself consumed");
        assert_eq!(probe["output_tokens"], 1);

        let c = entry(&report, "claude-personal");
        assert_eq!(c["support"], "observed", "the probe result is reflected");
        assert!(c.get("probe_error").is_none());
    }

    /// 1 つ失敗しても、他の credential は返る。
    #[tokio::test]
    async fn a_failing_probe_does_not_empty_the_list() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"usage":{"input_tokens":8,"output_tokens":1}}"#.to_owned(),
                unified_headers(),
            )
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[credentials.alive]
type = "claude_oauth"

[routes.alive]
provider = "anthropic"
credential = "alive"
url = "{upstream}"

[credentials.nowhere]
type = "claude_oauth"

[routes.nowhere]
provider = "anthropic"
credential = "nowhere"
url = "http://127.0.0.1:9"
"#
        ))
        .await;

        let report = get(&base, "/llm-gateway/usage?refresh=true").await;
        assert_eq!(report["probe"]["requests"], 2);

        let alive = entry(&report, "alive");
        assert_eq!(alive["support"], "observed");
        assert!(alive.get("probe_error").is_none());

        let dead = entry(&report, "nowhere");
        assert_eq!(dead["support"], "unobserved");
        assert!(
            !dead["probe_error"].as_str().unwrap().is_empty(),
            "describes what happened: {dead}"
        );
    }

    /// 上限に当たった応答からも読む (むしろそのときこそ見たい)。
    #[tokio::test]
    async fn a_rate_limited_probe_still_yields_a_snapshot() {
        let upstream = fake_upstream(|| {
            let mut headers = unified_headers();
            headers.push((
                "anthropic-ratelimit-unified-5h-status".into(),
                "rejected".into(),
            ));
            (429, r#"{"error":"rate_limit"}"#.to_owned(), headers)
        })
        .await;

        let base = serve_with_default_ns(&format!(
            r#"
[credentials.busy]
type = "claude_oauth"

[routes.busy]
provider = "anthropic"
credential = "busy"
url = "{upstream}"
"#
        ))
        .await;

        let c = entry(&get(&base, "/llm-gateway/usage?refresh=true").await, "busy").clone();
        assert_eq!(
            c["support"], "observed",
            "the headers are read even on a 429"
        );
        assert!(
            c["probe_error"].as_str().unwrap().contains("429"),
            "the failure is not hidden either: {c}"
        );
    }

    /// 死活監視と同じで、トークンは要らない (DR-0007)。
    #[tokio::test]
    async fn usage_needs_no_token() {
        let base = serve_with_default_ns(
            r#"
[routes.cpa]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]
"#,
        )
        .await;

        let resp = reqwest::get(format!("{base}/llm-gateway/usage"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    /// namespace 付きでは生やさない (gateway 自身の機能なので)。
    #[tokio::test]
    async fn usage_is_not_namespaced() {
        let base = serve_with_default_ns("").await;
        let resp = reqwest::get(format!("{base}/ns-default/llm-gateway/usage"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
    }

    /// 値を見る。`refresh=false` を「付いている」と読むと、消費しない側を
    /// 選んだ相手に実リクエストを投げることになる。
    #[test]
    fn refresh_is_opt_in() {
        assert!(wants_refresh(Some("refresh=true")));
        assert!(wants_refresh(Some("refresh=1")));
        assert!(wants_refresh(Some("x=1&refresh=true")));

        for off in [None, Some(""), Some("refresh=false"), Some("refresh=0")] {
            assert!(!wants_refresh(off), "{off:?}");
        }
        assert!(
            !wants_refresh(Some("refresh")),
            "a valueless flag is treated as absent"
        );
    }
}

#[cfg(test)]
mod e2e_namespace_tests {
    use super::tests::{TOKEN, authed, captured_logs, recording_upstream, request_body, serve};
    use serde_json::Value;

    /// 2 つの namespace を持つ設定。見えるモデルが違う。
    ///
    /// `tokenless` は `auth_token` を書かない namespace。誰でも通れる。
    const TWO_NS: &str = r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5", "claude-fable-5", "gpt-5.6-sol"]

[ns.personal]
auth_token = "test-token"
[ns.personal.filter]
exclude = ["gpt-*"]
[ns.personal.aliases]
opus = "claude-opus-*"

[ns.work]
auth_token = "test-token"
[ns.work.filter]
exclude = ["claude-fable-*"]

[ns.locked]
auth_token = "secret-token"

[ns.tokenless]
"#;

    async fn ids(base: &str, path: &str) -> Vec<String> {
        let body: Value = authed(reqwest::Client::new().get(format!("{base}{path}")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// 同じ upstream を見ていても、namespace ごとに見えるモデルが違う。
    #[tokio::test]
    async fn each_namespace_sees_its_own_models() {
        let base = serve(TWO_NS).await;

        let personal = ids(&base, "/ns-personal/v1/models").await;
        assert!(personal.contains(&"claude-fable-5".to_owned()));
        assert!(
            !personal.iter().any(|m| m.starts_with("gpt-")),
            "personal hides gpt: {personal:?}"
        );
        assert!(
            personal.contains(&"opus".to_owned()),
            "aliases are per namespace too"
        );

        let work = ids(&base, "/ns-work/v1/models").await;
        assert!(work.contains(&"gpt-5.6-sol".to_owned()));
        assert!(
            !work.contains(&"claude-fable-5".to_owned()),
            "work hides fable: {work:?}"
        );
        assert!(!work.contains(&"opus".to_owned()), "aliases are not shared");
    }

    /// 同じ口でも、名乗った相手によって返す形が変わる (DR-0025 追補)。
    ///
    /// codex CLI へ Anthropic 形式を返すと `missing field models` で一覧の
    /// 更新に失敗する。逆に Claude Code / curl へ codex の形を返しても読めない。
    #[tokio::test]
    async fn the_list_takes_the_shape_the_client_can_read() {
        let base = serve(TWO_NS).await;
        let get = || reqwest::Client::new().get(format!("{base}/ns-personal/v1/models"));

        let plain: Value = authed(get()).send().await.unwrap().json().await.unwrap();
        assert_eq!(plain["object"], "list", "curl and Claude Code read this");
        assert!(plain["data"].is_array());
        assert!(plain.get("models").is_none());

        for named in ["originator", "user-agent"] {
            let codex: Value = authed(get().header(named, "codex_cli_rs/0.153.4 (Macos 25.5.0)"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(
                codex["models"].is_array(),
                "`{named}` names a codex client: {codex}"
            );
            assert!(codex.get("data").is_none(), "{codex}");
        }
    }

    /// 設定していない namespace は 404。使えるものを教える。
    #[tokio::test]
    async fn unknown_namespace_is_rejected() {
        let base = serve(TWO_NS).await;
        let resp = authed(reqwest::Client::new().get(format!("{base}/ns-nope/v1/models")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);

        let body: Value = resp.json().await.unwrap();
        let msg = body["error"]["message"].as_str().unwrap();
        assert!(msg.contains("nope"), "{msg}");
        assert!(msg.contains("personal"), "lists what's available: {msg}");
    }

    /// トークンを設定した namespace は、合っていないと通さない。
    ///
    /// 通さなかったことは記録に残す。どの namespace で弾いたか分からないと、
    /// 設定の書き間違いとトークンの誤りを切り分けられない。
    #[tokio::test]
    async fn namespace_token_is_checked() {
        let logs = captured_logs();
        let base = serve(TWO_NS).await;
        let client = reqwest::Client::new();

        let without = client
            .get(format!("{base}/ns-locked/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(without.status(), 401, "no token means denied");

        let wrong = client
            .get(format!("{base}/ns-locked/v1/models"))
            .header("authorization", "Bearer nope")
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 401);

        let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let refused = text
            .lines()
            .find(|l| l.contains("refused the request") && l.contains("ns=locked"))
            .unwrap_or_else(|| panic!("no record of the denial:\n{text}"));
        assert!(
            refused.contains("status=401"),
            "what was returned: {refused}"
        );
        assert!(
            !refused.contains("secret-token"),
            "the token is not written: {refused}"
        );

        for value in ["Bearer secret-token", "secret-token"] {
            let ok = client
                .get(format!("{base}/ns-locked/v1/models"))
                .header("authorization", value)
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), 200, "{value} is allowed through");
        }
    }

    /// `auth_token` を書いていない namespace は、名乗り方に関わらず通す。
    ///
    /// 境界は手前 (tailnet / リバースプロキシ) で引く。クライアントに
    /// トークンを持たせないためでもある — Claude Code は
    /// `ANTHROPIC_AUTH_TOKEN` があるとサブスクとしての振る舞いをやめる
    /// (DR-0006)。
    #[tokio::test]
    async fn namespace_without_token_lets_everyone_in() {
        let base = serve(TWO_NS).await;
        let client = reqwest::Client::new();

        let bare = client
            .get(format!("{base}/ns-tokenless/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            bare.status(),
            200,
            "an unidentified caller is allowed through too"
        );

        for value in ["Bearer anything", TOKEN, "secret-token", ""] {
            let resp = client
                .get(format!("{base}/ns-tokenless/v1/models"))
                .header("authorization", value)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "{value:?} is allowed through too");
        }
    }

    /// トークンを求める namespace は、間違いをそのまま断る。
    ///
    /// 隣に認証なしの namespace があっても緩まない。
    #[tokio::test]
    async fn a_locked_namespace_still_checks_its_token() {
        let base = serve(TWO_NS).await;
        let client = reqwest::Client::new();

        let refused = client
            .get(format!("{base}/ns-locked/v1/models"))
            .header("authorization", "Bearer nope")
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 401);

        let message: Value = refused.json().await.unwrap();
        let message = message["error"]["message"].as_str().unwrap();
        assert!(message.contains("wrong token"), "{message}");
        assert!(
            message.contains("locked"),
            "identifies which namespace: {message}"
        );
    }

    /// クライアントが名乗った認証情報を upstream へ渡さない。
    ///
    /// 認証なしの namespace では、Claude Code がサブスクの OAuth トークンを
    /// そのまま送ってくる。これが upstream へ抜けると、こちらが選んだ認証情報
    /// ではなく**クライアントのアカウント**で課金される。認証を掛けない以上、
    /// 剥がし漏れは事故に直結する (DR-0006)。
    #[tokio::test]
    async fn the_clients_own_credentials_never_reach_upstream() {
        const LEAKED: &str = "sk-ant-oat01-must-not-leak";

        // 転送先が自分で認証を持つ経路と、こちらが認証情報を付ける経路の両方を見る。
        for (credential, authenticated) in [
            ("", false),
            ("[credentials.a]\ntype = \"claude_oauth\"\n", true),
        ] {
            let (upstream, seen) = recording_upstream().await;
            let credential_ref = if credential.is_empty() {
                ""
            } else {
                "credential = \"a\""
            };
            // 認証を書かない namespace = 誰でも通る面。
            let base = serve(&format!(
                r#"
{credential}
[routes.a]
provider = "anthropic"
{credential_ref}
url = "{upstream}"
models = ["m"]

[[ns.open.routing]]
models = ["m"]
routes = ["a"]

[ns.open]
"#
            ))
            .await;

            let resp = reqwest::Client::new()
                .post(format!("{base}/ns-open/v1/messages"))
                .header("authorization", format!("Bearer {LEAKED}"))
                .header("x-api-key", LEAKED)
                .header("anthropic-version", "2023-06-01")
                .json(&request_body())
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                200,
                "passes through since it's an unauthenticated surface (authenticated={authenticated})"
            );

            // 見るのは転送された分だけ (一覧の問い合わせと混ぜない)。
            let sent = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|req| req.starts_with("POST"))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
                .to_lowercase();
            assert!(
                !sent.is_empty(),
                "the forward arrived (authenticated={authenticated})"
            );
            assert!(
                !sent.contains(LEAKED),
                "the presented credential leaked through (authenticated={authenticated}):\n{sent}"
            );
            assert!(
                !sent.contains("x-api-key"),
                "the field is dropped entirely (authenticated={authenticated}):\n{sent}"
            );
            assert!(
                sent.contains("anthropic-version: 2023-06-01"),
                "an unrelated header is not dropped (authenticated={authenticated}):\n{sent}"
            );

            if authenticated {
                assert!(
                    sent.contains("authorization: bearer tok"),
                    "replaced with the credential we chose:\n{sent}"
                );
            } else {
                assert!(
                    !sent.contains("authorization:"),
                    "nothing is added for a relay route that owns its own auth:\n{sent}"
                );
            }
        }
    }

    /// `[ns.default]` を書かなければ `/v1/...` は 404。
    ///
    /// 既定 namespace を特別扱いしないので、`/v1/...` は `/ns-default/...`
    /// と同じ扱いになる。「名前を明示したリクエストしか受けない」構成は
    /// `[ns.default]` を書かないことで実現できる (DR-0006)。
    #[tokio::test]
    async fn plain_path_is_404_without_a_default_namespace() {
        let base = serve(TWO_NS).await;

        let client = reqwest::Client::new();
        let listing = authed(client.get(format!("{base}/v1/models")))
            .send()
            .await
            .unwrap();
        assert_eq!(listing.status(), 404, "/v1/models");

        let sending = authed(client.post(format!("{base}/v1/messages")))
            .json(&serde_json::json!({"model": "claude-opus-5", "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(sending.status(), 404, "/v1/messages");

        let body: Value = authed(reqwest::Client::new().get(format!("{base}/v1/models")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let msg = body["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("default"),
            "identifies which namespace is missing: {msg}"
        );
    }

    /// `[ns.default]` を書けば `/v1/...` が使える。
    #[tokio::test]
    async fn plain_path_works_once_the_default_namespace_exists() {
        let base = super::tests::serve_with_default_ns(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5"]
"#,
        )
        .await;

        assert_eq!(
            ids(&base, "/v1/models").await,
            ids(&base, "/ns-default/v1/models").await,
            "`/v1/...` is the same as `/ns-default/...`"
        );
        assert!(
            ids(&base, "/v1/models")
                .await
                .contains(&"claude-opus-5".to_owned())
        );
    }

    /// 死活監視の口は、認証を設定した namespace があっても通る。
    ///
    /// ここが認証に巻き込まれると、前段の監視が落ちて upstream ごと
    /// 切り離される。業務のエンドポイントと分けてある理由がこれ。
    #[tokio::test]
    async fn healthz_needs_no_token() {
        let base = serve(TWO_NS).await;
        let resp = reqwest::get(format!("{base}/llm-gateway/healthz"))
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await.unwrap(), "ok");
    }

    /// 走っている版は、認証なしでそのまま聞ける。
    ///
    /// ディスクに置かれた binary の版と食い違っていれば「入れ替えたのに
    /// 上げ直していない」が分かる。それを言えるのは走っている側だけ。
    #[tokio::test]
    async fn the_running_version_can_be_asked_for() {
        let base = serve(TWO_NS).await;
        let resp = reqwest::get(format!("{base}/llm-gateway/version"))
            .await
            .unwrap();

        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            body["version"],
            serde_json::json!(env!("CARGO_PKG_VERSION"))
        );
    }

    /// 死活監視の口は namespace を取らない。
    #[tokio::test]
    async fn healthz_is_not_namespaced() {
        let base = serve(TWO_NS).await;
        let resp = reqwest::get(format!("{base}/ns-locked/llm-gateway/healthz"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "not conjured when a namespace is given");
    }
}

#[cfg(test)]
mod namespace_tests {
    use super::*;

    #[test]
    fn extracts_namespace_from_path() {
        assert_eq!(namespace_of("/ns-personal/v1/messages"), "personal");
        assert_eq!(namespace_of("/ns-work/v1/models"), "work");
    }

    /// 接頭辞が無ければ既定。単一の用途では namespace を意識せずに済む。
    #[test]
    fn plain_path_uses_the_default() {
        assert_eq!(namespace_of("/v1/messages"), "default");
        assert_eq!(namespace_of("/v1/models"), "default");
        assert_eq!(namespace_of("/"), "default");
        assert_eq!(namespace_of(""), "default");
    }

    /// `ns-` だけでは名前にならない。
    #[test]
    fn empty_namespace_name_falls_back() {
        assert_eq!(namespace_of("/ns-/v1/messages"), "default");
    }

    /// 接頭辞を付けるのは API のパスと見分けるため。
    /// `v1` を namespace 名と誤認しない。
    #[test]
    fn api_path_is_not_mistaken_for_a_namespace() {
        assert_eq!(namespace_of("/v1/messages/count_tokens"), "default");
    }

    #[test]
    fn strips_namespace_before_forwarding() {
        assert_eq!(upstream_path("/ns-personal/v1/messages"), "/v1/messages");
        assert_eq!(
            upstream_path("/ns-work/v1/messages/count_tokens"),
            "/v1/messages/count_tokens"
        );
    }

    /// 接頭辞が無ければそのまま。
    #[test]
    fn plain_path_is_unchanged() {
        assert_eq!(upstream_path("/v1/messages"), "/v1/messages");
        assert_eq!(upstream_path("/v1/models"), "/v1/models");
    }

    /// upstream は namespace を知らない。渡すパスに残してはいけない。
    #[test]
    fn upstream_never_sees_the_namespace() {
        for path in [
            "/ns-personal/v1/messages",
            "/ns-a/v1/models",
            "/ns-x/v1/messages/count_tokens",
        ] {
            assert!(
                !upstream_path(path).contains("ns-"),
                "{path} → {}",
                upstream_path(path)
            );
        }
    }
}

#[cfg(test)]
mod stats_tests {
    use super::tests::{authed, fake_upstream, serve_with_default_ns};
    use super::*;
    use serde_json::json;

    /// 集計の置き場を試験用に差し替える設定断片。
    ///
    /// 指定しないと実運用の state ディレクトリを読み書きしてしまう。
    fn stats_dir(dir: &std::path::Path) -> String {
        format!("[stats]\ndir = \"{}\"\n", dir.display())
    }

    /// 転送 1 本で集計が現れる。
    #[tokio::test]
    async fn a_forwarded_request_shows_up_in_the_stats() {
        let upstream = fake_upstream(|| {
            (
                200,
                r#"{"type":"message","content":[],"usage":{"input_tokens":18,
                    "output_tokens":16,"cache_creation_input_tokens":2,
                    "cache_read_input_tokens":3}}"#
                    .to_owned(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&format!(
            r#"
{}
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            stats_dir(dir.path())
        ))
        .await;

        let resp = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({
                    "model": "m",
                    "max_tokens": 8,
                    "messages": [{"role": "user", "content": "hi"}],
                })),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 200);
        // 本文を読み切って、集計が確定するまで待つ。
        let _ = resp.text().await.unwrap();

        let report: Value = reqwest::get(format!("{base}/llm-gateway/stats"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let days = report["days"].as_object().expect("a per-day table");
        assert_eq!(days.len(), 1, "one day's worth: {report}");
        let counters = &days.values().next().unwrap()["credentials"]["-"]["m"];
        assert_eq!(counters["requests"], 1);
        // トークンは区分ごとの表で出る (DR-0014 §4 の正規レコード)。
        assert_eq!(
            counters["tokens"],
            json!({
                "input": 18,
                "output": 16,
                "input.cache_creation": 2,
                "input.cache_read": 3,
            }),
            "{report}"
        );
    }

    /// prompt の長さで単価が変わるモデルは、1 本ずつどちらの単価かを分けて積み、
    /// 額もそれぞれの単価で出す。
    ///
    /// Haiku 5.5 の公式の料金表 (2026-12-22): prompt (input + cache read + cache
    /// write) が 100,000 トークンまでの 1 本は input $0.10 / output $0.50、超えた
    /// 1 本は input $0.50 / cache read $0.05 / output $2.50 (100 万トークンあたり)。
    ///
    /// - 1 本目: input 100,000 ちょうど。超えていないので安い側。
    ///   $0.01 + output 1,000 x $0.50 = $0.0105
    /// - 2 本目: input 40,010 + cache read 60,000 = 100,010。cache hit が大半でも
    ///   超えているので、cache read も output も高い側。
    ///   $0.020005 + $0.003 + output 1,000 x $2.50 = $0.025505
    ///
    /// 2 本を足した数 (prompt 200,010) で判定すると 1 本目まで高い側になる。
    /// 受け口が転送の結果に添えた単価を集計へ渡していないと、2 本目も安い側に
    /// なる。どちらも合計が $0.036005 からずれる。
    #[tokio::test]
    async fn a_long_prompt_is_priced_per_request() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream = fake_upstream({
            let calls = Arc::clone(&calls);
            move || {
                let usage = match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => r#"{"input_tokens":100000,"output_tokens":1000}"#,
                    _ => {
                        r#"{"input_tokens":40010,"output_tokens":1000,"cache_read_input_tokens":60000}"#
                    }
                };
                (
                    200,
                    format!(r#"{{"type":"message","content":[],"usage":{usage}}}"#),
                    vec![("content-type".into(), "application/json".into())],
                )
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&format!(
            r#"
{}
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["claude-haiku-5-5"]

[[ns.default.routing]]
models = ["claude-haiku-5-5"]
routes = ["a"]
"#,
            stats_dir(dir.path())
        ))
        .await;

        for _ in 0..2 {
            let resp = authed(
                reqwest::Client::new()
                    .post(format!("{base}/v1/messages"))
                    .json(&json!({
                        "model": "claude-haiku-5-5",
                        "max_tokens": 8,
                        "messages": [{"role": "user", "content": "hi"}],
                    })),
            )
            .send()
            .await
            .unwrap();
            assert_eq!(resp.status(), 200);
            // 本文を読み切って、集計が確定するまで待つ。
            let _ = resp.text().await.unwrap();
        }

        let report: Value = reqwest::get(format!("{base}/llm-gateway/stats"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let row = &report["days"].as_object().unwrap().values().next().unwrap()["credentials"]["-"]
            ["claude-haiku-5-5"];
        assert_eq!(row["requests"], 2, "{report}");
        assert_eq!(
            row["long_context"],
            json!({"tokens": {"input": 40010, "output": 1000, "input.cache_read": 60000}}),
            "only the second request is the long-context share: {report}"
        );
        assert_eq!(row["usd"], json!(0.036005), "{report}");
    }

    /// SSE でも集計され、流れるバイト列は変わらない。
    #[tokio::test]
    async fn a_streamed_response_is_counted_without_being_altered() {
        let sse = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":1}}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":30,\"output_tokens\":40}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        let upstream = fake_upstream(move || {
            (
                200,
                sse.to_owned(),
                vec![("content-type".into(), "text/event-stream".into())],
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&format!(
            r#"
{}
[routes.a]
provider = "anthropic"
url = "{upstream}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            stats_dir(dir.path())
        ))
        .await;

        let body = authed(
            reqwest::Client::new()
                .post(format!("{base}/v1/messages"))
                .json(&json!({"model": "m", "stream": true, "messages": []})),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

        assert_eq!(body, sse, "not a single byte changes even while observed");

        let report: Value = reqwest::get(format!("{base}/llm-gateway/stats"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let counters =
            &report["days"].as_object().unwrap().values().next().unwrap()["credentials"]["-"]["m"];
        assert_eq!(counters["tokens"]["input"], 30);
        assert_eq!(
            counters["tokens"]["output"], 40,
            "the final cumulative value; the message_start's 1 is not added"
        );
    }

    /// 何も通していなければ空で返る (壊れずに)。
    #[tokio::test]
    async fn stats_are_empty_before_anything_is_forwarded() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&stats_dir(dir.path())).await;

        let resp = reqwest::get(format!("{base}/llm-gateway/stats"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let report: Value = resp.json().await.unwrap();
        assert!(report["days"].as_object().unwrap().is_empty(), "{report}");
        assert!(
            report["generated_at"].as_i64().unwrap() > 1_700_000_000_000,
            "when it was created, in milliseconds: {report}"
        );
    }

    /// 読めない `days` は断る。黙って既定に落とすと、絞ったつもりの相手が
    /// 別の範囲を見ることになる。
    #[tokio::test]
    async fn an_unreadable_days_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&stats_dir(dir.path())).await;

        let resp = reqwest::get(format!("{base}/llm-gateway/stats?days=lots"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        assert!(resp.text().await.unwrap().contains("days"));
    }

    #[test]
    fn days_defaults_to_a_week() {
        assert_eq!(requested_days(None), Ok(DEFAULT_DAYS));
        assert_eq!(requested_days(Some("")), Ok(DEFAULT_DAYS));
        assert_eq!(requested_days(Some("refresh=true")), Ok(DEFAULT_DAYS));
        assert_eq!(requested_days(Some("days=30")), Ok(30));
        assert_eq!(requested_days(Some("days=0")), Ok(0));
        assert!(requested_days(Some("days=-1")).is_err());
        assert!(requested_days(Some("days=")).is_err());
    }

    /// console の表示値は code#state、生 code の 2 形式を受け、空や欠損片は拒否する。
    #[test]
    fn pasted_authorization_code_formats() {
        assert_eq!(pasted_code(" code#state "), Ok(("code", Some("state"))));
        assert_eq!(pasted_code("code"), Ok(("code", None)));
        for value in ["", "   ", "#state", "code#"] {
            assert!(pasted_code(value).is_err(), "{value:?}");
        }
    }

    /// 一覧は認可対象の選択だけを担い、コード入力先を credential 専用ページに限定する。
    #[tokio::test]
    async fn login_index_lists_login_links_without_forms() {
        let base = crate::tests::serve(
            r#"
[credentials.web]
type = "claude_oauth"
[credentials.local]
type = "codex_oauth"
"#,
        )
        .await;
        let response = reqwest::get(format!("{base}/llm-gateway/login"))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        assert!(
            body.contains("href=\"/llm-gateway/login/web/start\">Log in</a>"),
            "{body}"
        );
        assert!(!body.contains("<form"), "{body}");
        assert!(
            body.contains("llm-gateway login --type codex_oauth local"),
            "{body}"
        );
    }

    /// 変換できない本文は、設定の問題ではなくリクエストの問題として 400 で返す。
    #[tokio::test]
    async fn an_untranslatable_request_is_refused_as_invalid() {
        let response = error_response(
            "default",
            &Error::UntranslatableRequest("tool_result may only contain text blocks".to_owned()),
        );
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_str(&response_body(response).await).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("tool_result may only contain text blocks"),
            "{message}"
        );
        assert!(!message.contains("configuration"), "{message}");
    }

    /// 失敗の分類ごとの status: request 本文は 400、上流の中身は 502、上流に届かない
    /// のは 503、設定と内部は 500。
    #[tokio::test]
    async fn each_kind_of_failure_gets_its_status() {
        for (error, status, kind) in [
            (
                Error::UntranslatableRequest("request has no model".into()),
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                Error::upstream_response("Messages API", "response reading was interrupted"),
                StatusCode::BAD_GATEWAY,
                "api_error",
            ),
            (
                Error::Internal("could not build the HTTP client".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
            ),
            (
                Error::Config("route `a` has no discovery credential".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
            ),
        ] {
            let response = error_response("default", &error);
            assert_eq!(response.status(), status, "{error}");
            let body: serde_json::Value =
                serde_json::from_str(&response_body(response).await).unwrap();
            assert_eq!(body["error"]["type"], kind, "{error}");
        }
    }

    async fn response_body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn web_login_gateway() -> Gateway<crate::tests::StaticStore> {
        let config: llm_gateway::Config = toml::from_str(
            r#"
[credentials.web]
type = "claude_oauth"
"#,
        )
        .unwrap();
        Gateway::new(&config, crate::tests::StaticStore).unwrap()
    }

    /// 開始ページは対象名、別タブの認可リンク、手順、唯一の貼り付けフォームを示す。
    #[tokio::test]
    async fn login_start_returns_the_credential_page() {
        let base = crate::tests::serve(
            r#"
[credentials.web]
type = "claude_oauth"
"#,
        )
        .await;
        let response = reqwest::get(format!("{base}/llm-gateway/login/web/start"))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        assert!(body.contains("Authorize web"), "{body}");
        assert!(
            body.contains("target=\"_blank\" rel=\"noopener\""),
            "{body}"
        );
        assert!(
            body.contains("https://claude.ai/oauth/authorize?"),
            "{body}"
        );
        assert!(
            body.contains(
                "redirect_uri=https%3A%2F%2Fconsole.anthropic.com%2Foauth%2Fcode%2Fcallback"
            ),
            "{body}"
        );
        assert!(
            body.contains("<form method=\"post\" action=\"/llm-gateway/login/web\">"),
            "{body}"
        );
        assert_eq!(body.matches("<form").count(), 1, "{body}");
        // 別プロファイルへ貼れるよう、同じ URL を readonly の input と copy ボタンでも出す。
        assert!(
            body.contains("<input type=\"text\" id=\"authorize-url\" readonly"),
            "{body}"
        );
        assert!(
            body.contains("<button type=\"button\" id=\"copy-url\">Copy</button>"),
            "{body}"
        );
        assert!(body.contains("navigator.clipboard.writeText"), "{body}");
        assert_eq!(
            body.matches("value=\"https://claude.ai/oauth/authorize?")
                .count(),
            1,
            "{body}"
        );
    }

    /// 貼り付け経路は state を単回消費し、交換・確認・保存後に対象名を返す。
    #[tokio::test]
    async fn pasted_login_exchanges_verifies_and_saves_once() {
        let exchange = fake_upstream(|| {
            (
                200,
                r#"{"access_token":"at","refresh_token":"rt","expires_in":28800}"#.into(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;
        let verify = fake_upstream(|| {
            (
                200,
                r#"{"data":[{"id":"m","created_at":"2026-07-24T00:00:00Z"}]}"#.into(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;
        let gateway = web_login_gateway();
        let authorization = llm_gateway::credential::oauth::begin_web();
        let state = authorization.state().to_owned();
        gateway
            .begin_web_login("web", "claude_oauth", authorization, now_unix())
            .unwrap();
        let auth = gateway
            .take_web_login("web", Some(&state), now_unix())
            .unwrap();
        let response = finish_web_login(
            &gateway,
            "web",
            auth,
            "the-code",
            Some(&exchange),
            Some(&verify),
        )
        .await;
        assert_eq!(response.status(), 200);
        let body = response_body(response).await;
        assert!(body.contains("Authorization succeeded"), "{body}");
        assert!(
            body.contains("Credential <code>web</code> was updated."),
            "{body}"
        );
        assert!(
            gateway
                .take_web_login("web", Some(&state), now_unix())
                .is_err()
        );
    }

    /// 置き場のファイルに claude_oauth を 1 つ置き、交換で `approved` を名乗る
    /// token が返る Web login を最後まで通す。戻り値は応答と、置き場のファイルの
    /// 前後の中身。
    async fn web_relogin(saved: &str, approved: &str) -> (Response, Vec<u8>, Vec<u8>) {
        let exchange_body = format!(
            r#"{{"access_token":"at-new","refresh_token":"rt-new","expires_in":28800,
                "account":{{"email_address":"{approved}"}}}}"#
        );
        let exchange = fake_upstream(move || {
            (
                200,
                exchange_body.clone(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;
        let verify = fake_upstream(|| {
            (
                200,
                r#"{"data":[{"id":"m","created_at":"2026-07-24T00:00:00Z"}]}"#.into(),
                vec![("content-type".into(), "application/json".into())],
            )
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"type":"claude_oauth","priority":10,
                    "payload":{{"access_token":"at-old","refresh_token":"rt-old",
                    "expired":"2099-01-01T00:00:00Z","email":"{saved}"}}}}"#
            ),
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let config: llm_gateway::Config = toml::from_str(
            r#"
[credentials.web]
type = "claude_oauth"
"#,
        )
        .unwrap();
        let store = llm_gateway::credential::file::FileStore::open(dir.path()).unwrap();
        let gateway = Gateway::new(&config, store).unwrap();

        let authorization = llm_gateway::credential::oauth::begin_web();
        let state = authorization.state().to_owned();
        gateway
            .begin_web_login("web", "claude_oauth", authorization, now_unix())
            .unwrap();
        let auth = gateway
            .take_web_login("web", Some(&state), now_unix())
            .unwrap();
        let response = finish_web_login(
            &gateway,
            "web",
            auth,
            "the-code",
            Some(&exchange),
            Some(&verify),
        )
        .await;
        let after = std::fs::read(&path).unwrap();
        (response, before, after)
    }

    /// Web login で別のアカウントを承認したら、保存せずに失敗のページを返す。
    ///
    /// ブラウザで別アカウントを承認したまま上書きすると、2 つの認証情報が同じ
    /// アカウントを指す状態に黙って落ちる。ページには両方のアカウント (email) と
    /// 直し方を出し、置き場のファイルは 1 バイトも変えない。email は利用者が
    /// 入れた値ではないが、画面に差し込む値は全てエスケープする。
    #[tokio::test]
    async fn web_login_as_another_account_is_refused_without_saving() {
        let (response, before, after) =
            web_relogin("saved@example.com", "other+<b>@example.com").await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response_body(response).await;
        assert!(body.contains("Authorization failed"), "{body}");
        assert!(body.contains("saved@example.com"), "{body}");
        assert!(
            body.contains("other+&lt;b&gt;@example.com"),
            "escaped: {body}"
        );
        assert!(
            body.contains("&lt;name&gt;.json"),
            "says what to delete: {body}"
        );
        assert!(
            !body.contains("at-new") && !body.contains("rt-new"),
            "{body}"
        );
        assert_eq!(after, before, "nothing was written");
    }

    /// 同じアカウントの再ログインは今までどおり保存される。
    #[tokio::test]
    async fn web_login_as_the_same_account_is_saved() {
        let (response, before, after) =
            web_relogin("someone@example.com", "Someone@example.com").await;

        assert_eq!(response.status(), 200);
        assert_ne!(after, before);
        assert!(String::from_utf8(after).unwrap().contains("at-new"));
    }

    /// callback は公開 endpoint ではないため、同じ形のパスは 404 になる。
    #[tokio::test]
    async fn callback_route_is_not_found() {
        let base = crate::tests::serve(
            r#"
[credentials.web]
type = "claude_oauth"
"#,
        )
        .await;
        let response = reqwest::get(format!(
            "{base}/llm-gateway/login/web/callback?code=c&state=s"
        ))
        .await
        .unwrap();
        assert_eq!(response.status(), 404);
    }

    /// local-only credential を Web で開始しても認可 URL へ進めず 400 を返す。
    #[tokio::test]
    async fn local_only_login_start_is_rejected() {
        let base = crate::tests::serve(
            r#"
[credentials.local]
type = "codex_oauth"
"#,
        )
        .await;
        let response = reqwest::get(format!("{base}/llm-gateway/login/local/start"))
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
    }

    /// 大きすぎる日数は上限で抑える。
    ///
    /// 抑えないと日数を秒に直す掛け算が桁あふれし、絞り込みの起点が未来に
    /// 回って**何も返らない**。
    #[test]
    fn an_enormous_day_count_is_clamped() {
        let max = llm_gateway::stats::MAX_DAYS;
        assert_eq!(requested_days(Some("days=100000")), Ok(max));
        assert_eq!(
            requested_days(Some(&format!("days={}", usize::MAX))),
            Ok(max)
        );
        assert_eq!(
            requested_days(Some("days=36500")),
            Ok(max),
            "the limit itself"
        );
    }

    /// 極端な日数でも 200 が返る (落ちない)。
    #[tokio::test]
    async fn an_enormous_day_count_still_answers() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve_with_default_ns(&stats_dir(dir.path())).await;

        let resp = reqwest::get(format!("{base}/llm-gateway/stats?days={}", usize::MAX))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    /// 時刻の欄は数値 1 つで、単位は Unix ミリ秒 (DR-0012)。
    ///
    /// 秒で出すと桁が 3 つ足りず、受け取った側は 1970 年代の時刻として読む。
    /// 取り違えは黙って通るので、桁の下限で検める。
    pub(crate) fn assert_times_are_milliseconds(value: &Value, path: &str) {
        /// Unix ミリ秒はこの桁を必ず超える (2001-09-09T01:46:40Z 相当)。秒で
        /// 数えた現在時刻がここへ届くのは西暦 33658 年。
        const MS_FLOOR: i64 = 1_000_000_000_000;
        /// 時刻を運ぶ欄の名前。長さの欄 (`window_seconds`) は単位を名前に
        /// 持つので、ここには入らない。
        const TIMES: &[&str] = &[
            "generated_at",
            "observed_at",
            "reset",
            "resets_at",
            "until",
            "at",
            "expires_at",
            "last_success_at",
            "created_at",
            "updated_at",
        ];

        match value {
            Value::Object(fields) => {
                for (key, child) in fields {
                    assert!(
                        !key.ends_with("_iso"),
                        "the same moment is spelled a second way at {path}.{key}"
                    );
                    if TIMES.contains(&key.as_str())
                        && let Some(at) = child.as_i64()
                    {
                        assert!(
                            at >= MS_FLOOR,
                            "{path}.{key} looks like seconds, not milliseconds: {at}"
                        );
                    }
                    assert_times_are_milliseconds(child, &format!("{path}.{key}"));
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    assert_times_are_milliseconds(child, &format!("{path}[{index}]"));
                }
            }
            _ => {}
        }
    }

    /// usage / status / stats の 3 つが同じ時刻の形で答える。
    ///
    /// 3 つを 1 つの試験で見るのは、揃っていることそのものが要件だから。
    /// 片方だけ直しても気付けない形にしない。
    #[tokio::test]
    async fn every_report_speaks_one_time_format() {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::tests::serve_with_default_ns(&format!(
            r#"
[stats]
dir = "{}"

[status.sources.provider]
type = "link"
page_url = "https://status.example/"

[credentials.claude-personal]
type = "claude_oauth"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"
status_source = "provider"
url = "https://upstream.invalid"
"#,
            dir.path().display()
        ))
        .await;

        for path in [
            "/llm-gateway/usage",
            "/llm-gateway/status",
            "/llm-gateway/stats",
        ] {
            let response = reqwest::get(format!("{base}{path}")).await.unwrap();
            assert_eq!(response.status(), 200, "{path}");
            let report: Value = response.json().await.unwrap();
            assert!(
                report["generated_at"].as_i64().is_some(),
                "{path} says when it was made: {report}"
            );
            assert_times_are_milliseconds(&report, path);
        }
    }

    /// status endpoint は source の有無にかかわらず configured service をすべて 200 で返す。
    #[tokio::test]
    async fn status_endpoint_returns_every_configured_service() {
        let base = crate::tests::serve(
            r#"
[routes.first]
provider = "anthropic"
models = ["m1"]
[routes.second]
provider = "anthropic"
models = ["m2"]
"#,
        )
        .await;
        let response = reqwest::get(format!("{base}/llm-gateway/status"))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let report: Value = response.json().await.unwrap();
        let ids = report["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
    }

    /// refresh=true も report endpoint の成功契約を保ち、fetch 不要な link source を待たずに返す。
    #[tokio::test]
    async fn status_refresh_query_returns_a_report() {
        let base = crate::tests::serve(
            r#"
[status.sources.provider]
type = "link"
page_url = "https://status.example/"
[routes.route]
provider = "anthropic"
status_source = "provider"
models = ["m"]
"#,
        )
        .await;
        let response = reqwest::get(format!("{base}/llm-gateway/status?refresh=true"))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let report: Value = response.json().await.unwrap();
        assert_eq!(report["services"][0]["id"], "provider");
        assert_eq!(report["services"][0]["official"]["state"], "unknown");
    }
}

#[cfg(test)]
mod passthrough_tests {
    use super::tests::{TOKEN, authed, serve};
    use std::sync::{Arc, Mutex};

    /// 偽の上流が受けた 1 本。
    #[derive(Debug, Clone, Default)]
    struct Seen {
        method: String,
        path_and_query: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    /// 受けたものを覚え、固定の SSE とヘッダを返す上流。
    async fn fake_upstream() -> (String, Arc<Mutex<Vec<Seen>>>) {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let recorder = Arc::clone(&seen);
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let recorder = Arc::clone(&recorder);
            async move {
                let (parts, body) = request.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
                recorder.lock().unwrap().push(Seen {
                    method: parts.method.to_string(),
                    path_and_query: parts
                        .uri
                        .path_and_query()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    headers: parts
                        .headers
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
                        .collect(),
                    body,
                });
                (
                    axum::http::StatusCode::CREATED,
                    [
                        ("content-type", "text/event-stream"),
                        ("x-upstream-note", "kept"),
                        // 上流自身の枠。gateway が自分の枠を出す時は落とされる。
                        ("x-ratelimit-remaining", "999"),
                        ("retry-after", "7"),
                    ],
                    "data: {\"n\":1}\n\ndata: [DONE]\n\n",
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    struct Setup {
        base: String,
        seen: Arc<Mutex<Vec<Seen>>>,
        _secrets: tempfile::TempDir,
    }

    /// `api.example.test` (bearer) と `keyed` (ヘッダ指定) の 2 つの行き先を持つ gateway。
    async fn setup() -> Setup {
        setup_with_allow(r#"["GET /v1/items", "POST /v1/items/*"]"#).await
    }

    async fn setup_with_allow(allow: &str) -> Setup {
        let (upstream, seen) = fake_upstream().await;
        let mut s = setup_at(&upstream, allow).await;
        s.seen = seen;
        s
    }

    /// `upstream` を起点に立てる。`seen` は空 (呼び出し側が差し替える)。
    /// 既定の namespace の allowlist。行き先の側の判定を見る試験のために広く取る。
    const OPEN_NS_ALLOW: &str = r#"
"api.example.test" = ["GET /v1/*", "POST /v1/*", "DELETE /v1/*"]
keyed = ["GET /v1/*"]
nosecret = ["GET /v1/*"]
"#;

    async fn setup_at(upstream: &str, allow: &str) -> Setup {
        setup_full(upstream, allow, Some(OPEN_NS_ALLOW)).await
    }

    /// `ns_allow` は `[ns.default.allow]` の中身。`None` なら書かない (閉じた ns)。
    async fn setup_full(upstream: &str, allow: &str, ns_allow: Option<&str>) -> Setup {
        let seen = Arc::default();
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(
            secrets.path().join("ex.json"),
            r#"{"type":"static","payload":{"value":"sk-registered"}}"#,
        )
        .unwrap();
        let config = format!(
            r#"
[secret_store]
type = "file"
dir = "{dir}"

[upstreams."api.example.test"]
url = "{upstream}/base"
secret = "ex"
auth = "bearer"
allow = {allow}

[upstreams.keyed]
url = "{upstream}"
secret = "ex"
auth = {{ header = "x-api-key" }}
allow = ["GET /v1/items"]

[upstreams.nosecret]
url = "{upstream}"
secret = "missing"
auth = "bearer"
allow = ["GET /v1/items"]
"#,
            dir = secrets.path().display(),
        );
        let ns = match ns_allow {
            Some(list) => {
                format!("[ns.default]\nauth_token = \"{TOKEN}\"\n[ns.default.allow]\n{list}")
            }
            None => format!("[ns.default]\nauth_token = \"{TOKEN}\"\n"),
        };
        Setup {
            base: serve(&format!("{config}\n{ns}")).await,
            seen,
            _secrets: secrets,
        }
    }

    /// 認証だけを登録済みのものへ差し替え、他は変えずに往復する。
    #[tokio::test]
    async fn the_authorization_is_replaced_and_the_rest_is_untouched() {
        let s = setup().await;
        let resp = authed(
            reqwest::Client::new()
                .post(format!(
                    "{}/ns-default/api.example.test/v1/items/7?q=a%20b&x=1",
                    s.base
                ))
                .header("x-client-note", "as-is")
                .body("{\"raw\": true}"),
        )
        .send()
        .await
        .unwrap();

        assert_eq!(resp.status(), 201, "the upstream status is returned as-is");
        assert_eq!(resp.headers()["x-upstream-note"], "kept");
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        assert_eq!(
            resp.text().await.unwrap(),
            "data: {\"n\":1}\n\ndata: [DONE]\n\n",
            "the SSE body is relayed byte for byte"
        );

        let seen = s.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.method, "POST");
        assert_eq!(seen.path_and_query, "/base/v1/items/7?q=a%20b&x=1");
        assert_eq!(seen.header("authorization"), Some("Bearer sk-registered"));
        assert!(
            !seen.headers.iter().any(|(_, v)| v.contains(TOKEN)),
            "the client's token never reaches the upstream"
        );
        assert_eq!(seen.header("x-client-note"), Some("as-is"));
        assert_eq!(seen.body, b"{\"raw\": true}");
    }

    /// ヘッダ指定の載せ方では、そのヘッダに秘密を載せ、クライアントの同名の値は落とす。
    #[tokio::test]
    async fn a_named_header_carries_the_secret() {
        let s = setup().await;
        let resp = authed(
            reqwest::Client::new()
                .get(format!("{}/ns-default/keyed/v1/items", s.base))
                .header("x-api-key", "client-value"),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 201);
        let seen = s.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.header("x-api-key"), Some("sk-registered"));
        assert_eq!(seen.header("authorization"), None);
    }

    /// 未登録の行き先・許可外のパス・許可外の method は、上流に問い合わせずに断る。
    #[tokio::test]
    async fn what_is_not_declared_never_reaches_the_upstream() {
        let s = setup().await;
        let client = reqwest::Client::new();
        for (method, path, status) in [
            ("GET", "/ns-default/unknown.example/v1/items", 404),
            ("GET", "/ns-default/api.example.test/v1/other", 404),
            ("DELETE", "/ns-default/api.example.test/v1/items", 405),
        ] {
            let resp = authed(client.request(method.parse().unwrap(), format!("{}{path}", s.base)))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), status, "{method} {path}");
        }
        assert!(s.seen.lock().unwrap().is_empty(), "nothing went out");
    }

    /// 秘密が読めなければ 502 で、上流には出さない。
    #[tokio::test]
    async fn an_unreadable_secret_is_a_502() {
        let s = setup().await;
        let resp =
            authed(reqwest::Client::new().get(format!("{}/ns-default/nosecret/v1/items", s.base)))
                .send()
                .await
                .unwrap();
        assert_eq!(resp.status(), 502);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["type"], "error");
        let text = body.to_string();
        assert!(
            text.contains("upstream secret unavailable"),
            "says what kind of failure: {text}"
        );
        let dir = s._secrets.path().display().to_string();
        assert!(
            !text.contains("secrets/") && !text.contains(&dir) && !text.contains(".json"),
            "no local path leaks: {text}"
        );
        assert!(s.seen.lock().unwrap().is_empty());
    }

    /// ns 認証は LLM 経路と同じく効く。
    #[tokio::test]
    async fn the_namespace_token_is_checked_first() {
        let s = setup().await;
        let resp = reqwest::Client::new()
            .get(format!("{}/ns-default/api.example.test/v1/items", s.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert!(s.seen.lock().unwrap().is_empty());
    }

    /// 既存の LLM 経路と gateway 自身の口は、中継の経路に飲まれない。
    #[tokio::test]
    async fn existing_paths_keep_their_meaning() {
        let s = setup().await;
        let client = reqwest::Client::new();
        let models = authed(client.get(format!("{}/ns-default/v1/models", s.base)))
            .send()
            .await
            .unwrap();
        assert_eq!(models.status(), 200, "the LLM list still answers");
        let healthz = client
            .get(format!("{}/llm-gateway/healthz", s.base))
            .send()
            .await
            .unwrap();
        assert_eq!(healthz.status(), 200);
        for reserved in ["llm-gateway", "llm", "v1"] {
            let resp = authed(client.get(format!("{}/ns-default/{reserved}/x/y", s.base)))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 404, "{reserved}");
        }
        assert!(s.seen.lock().unwrap().is_empty());
    }

    /// 生の要求を 1 本送り、状態コードを返す (クライアント側でパスを正規化させない)。
    async fn raw_status(base: &str, method: &str, path: &str) -> u16 {
        raw_status_with(base, method, path, "connection: close\r\n").await
    }

    /// [`raw_status`] に、そのまま書くヘッダ行 (`name: value\r\n` の並び) を足す。
    async fn raw_status_with(base: &str, method: &str, path: &str, extra: &str) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let authority = base.trim_start_matches("http://");
        let mut sock = tokio::net::TcpStream::connect(authority).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nhost: {authority}\r\nauthorization: Bearer {TOKEN}\r\n{extra}\r\n"
        );
        sock.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        sock.read_to_string(&mut response).await.unwrap();
        response
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line: {response:?}"))
    }

    /// 上流で別の場所へ読み替わりうるパスは、許可に当たっていても上流へ出さない。
    #[tokio::test]
    async fn paths_that_could_move_upstream_are_refused() {
        let s = setup_with_allow(r#"["GET /v1/*"]"#).await;
        for path in ["/v1/../admin", "/v1/%2e%2e/admin", "/v1//x", "/v1/a%2Fb"] {
            let status = raw_status(
                &s.base,
                "GET",
                &format!("/ns-default/api.example.test{path}"),
            )
            .await;
            assert_eq!(status, 404, "{path}");
        }
        assert!(s.seen.lock().unwrap().is_empty(), "nothing went out");
    }

    /// `Connection:` で名指ししたヘッダは、その接続限りのものなので上流へ持っていかない。
    #[tokio::test]
    async fn headers_named_by_connection_stay_on_this_hop() {
        let s = setup().await;
        let status = raw_status_with(
            &s.base,
            "GET",
            "/ns-default/api.example.test/v1/items",
            "connection: close, x-private\r\nx-private: hop\r\nx-kept: end-to-end\r\n",
        )
        .await;
        assert_eq!(status, 201);
        let seen = s.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.header("x-private"), None);
        assert_eq!(seen.header("x-kept"), Some("end-to-end"));
    }

    /// 上流の redirect は追わず、3xx をそのまま返す (登録した行き先の外へ出ない)。
    #[tokio::test]
    async fn a_redirect_is_returned_not_followed() {
        let (elsewhere, elsewhere_seen) = fake_upstream().await;
        let redirecting = axum::Router::new().fallback(move || {
            let to = format!("{elsewhere}/stolen");
            async move {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, to)],
                    "",
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, redirecting).await;
        });
        let s = setup_at(&upstream, r#"["GET /v1/items"]"#).await;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = authed(client.get(format!("{}/ns-default/api.example.test/v1/items", s.base)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 302);
        assert!(
            resp.headers()["location"]
                .to_str()
                .unwrap()
                .ends_with("/stolen"),
            "Location is passed on untouched"
        );
        assert!(
            elsewhere_seen.lock().unwrap().is_empty(),
            "the gateway did not go there"
        );
    }

    /// 一度読めた秘密でも、ファイルが消えたら次の要求は 502 (控えで通さない)。
    #[tokio::test]
    async fn a_removed_secret_stops_the_next_request() {
        let s = setup().await;
        let url = format!("{}/ns-default/keyed/v1/items", s.base);
        let first = authed(reqwest::Client::new().get(&url))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 201);
        std::fs::remove_file(s._secrets.path().join("ex.json")).unwrap();
        let second = authed(reqwest::Client::new().get(&url))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), 502);
        assert_eq!(
            s.seen.lock().unwrap().len(),
            1,
            "the second one did not go out"
        );
    }

    /// 上流の起点は scheme / host を検査し、userinfo・クエリ・fragment を断る。
    #[test]
    fn an_upstream_origin_is_checked_on_load() {
        for url in [
            "https://api.example/x?y=",
            "https://user:pw@host/",
            "ftp://host/",
        ] {
            let config: llm_gateway::Config = toml::from_str(&format!(
                "[upstreams.u]\nurl = \"{url}\"\nsecret = \"s\"\nauth = \"bearer\"\nallow = []\n"
            ))
            .unwrap();
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("upstream url"), "{url}: {err}");
        }
    }

    /// namespace の allowlist に無い行き先 / パス / method は、上流に問い合わせずに断る。
    /// 断った理由は知らせに `ns_allow` として載る。
    #[tokio::test]
    async fn the_namespace_allow_list_is_checked_before_the_upstream() {
        let (upstream, seen) = fake_upstream().await;
        let mut s = setup_full(
            &upstream,
            r#"["GET /v1/items", "POST /v1/items/*", "DELETE /v1/items"]"#,
            Some(r#""api.example.test" = ["GET /v1/items"]"#),
        )
        .await;
        s.seen = seen;
        let client = reqwest::Client::new();
        for (method, path, status) in [
            ("GET", "/ns-default/keyed/v1/items", 404),
            ("GET", "/ns-default/api.example.test/v1/other", 404),
            ("DELETE", "/ns-default/api.example.test/v1/items", 405),
            ("POST", "/ns-default/api.example.test/v1/items/1", 404),
        ] {
            let resp = authed(client.request(method.parse().unwrap(), format!("{}{path}", s.base)))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), status, "{method} {path}");
        }
        assert!(s.seen.lock().unwrap().is_empty(), "nothing went out");

        // 両方の allow を通るものだけが届く。
        let ok = authed(client.get(format!("{}/ns-default/api.example.test/v1/items", s.base)))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 201);
        assert_eq!(s.seen.lock().unwrap().len(), 1);
    }

    /// allow を書かない namespace は、中継を何も通さない。
    #[tokio::test]
    async fn a_namespace_without_an_allow_list_relays_nothing() {
        let (upstream, seen) = fake_upstream().await;
        let mut s = setup_full(&upstream, r#"["GET /v1/items"]"#, None).await;
        s.seen = seen;
        let resp = authed(
            reqwest::Client::new().get(format!("{}/ns-default/api.example.test/v1/items", s.base)),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 404);
        assert!(s.seen.lock().unwrap().is_empty());
    }

    /// 断った理由は、namespace の側か行き先の側かが知らせで分かる。
    #[tokio::test]
    async fn the_refusal_reason_is_announced() {
        let (upstream, _seen) = fake_upstream().await;
        let config: llm_gateway::Config = toml::from_str(&format!(
            "[upstreams.u]\nurl = \"{upstream}\"\nsecret = \"ex\"\nauth = \"bearer\"\nallow = [\"GET /a\"]\n[ns.default]\n"
        ))
        .unwrap();
        let secrets = tempfile::tempdir().unwrap();
        let mut config = config;
        config.secret_store = llm_gateway::config::SecretStore::File {
            dir: Some(secrets.path().to_path_buf()),
        };
        let gateway = llm_gateway::Gateway::new(&config, crate::tests::StaticStore).unwrap();
        let mut watching = gateway.events().subscribe();
        let headers = axum::http::HeaderMap::new();
        let principal = || llm_gateway::config::Principal {
            ns: "default".into(),
            subject: None,
            kid: None,
        };
        for (ns_allow, path, reason) in [
            (vec![], "/a", "ns_allow"),
            (
                vec![("u".to_owned(), vec!["GET /*".parse().unwrap()])],
                "/b",
                "upstream_allow",
            ),
        ] {
            let ns_allow: std::collections::BTreeMap<_, _> = ns_allow.into_iter().collect();
            let refusal = gateway
                .relay(llm_gateway::passthrough::Relay {
                    principal: principal(),
                    ns_allow: &ns_allow,
                    upstream: "u",
                    method: axum::http::Method::GET,
                    path,
                    query: None,
                    headers: &headers,
                    body: futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>(
                    ),
                })
                .await
                .unwrap_err();
            assert_eq!(refusal.reason(), reason);
            let json = serde_json::to_value(watching.try_recv().unwrap()).unwrap();
            assert_eq!(json["refused"], reason, "{json}");
            assert_eq!(json["status"], 404);
        }
    }

    /// namespace の allowlist でも、method を `*` で束ねる書き方は読み込みで断る。
    #[test]
    fn a_wildcard_method_is_refused_on_load() {
        let err = toml::from_str::<llm_gateway::Config>(
            "[ns.default.allow]\n\"api.example.test\" = [\"* /v1/*\"]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("each method"), "{err}");
    }

    /// 置き場の設定は `[secret_store]`。`[secrets] type` は移った先を言って断る。
    #[test]
    fn the_secret_store_moved_from_secrets() {
        let config: llm_gateway::Config =
            toml::from_str("[secret_store]\ntype = \"file\"\ndir = \"/tmp/s\"\n").unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.secret_store.resolve_dir(),
            std::path::PathBuf::from("/tmp/s")
        );

        let err = toml::from_str::<llm_gateway::Config>("[secrets]\ntype = \"file\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[secret_store]"), "{err}");
    }

    /// 枠のある秘密で gateway を立てる。時計は `clock` で動かせる。
    type Limited = (
        String,
        Arc<Mutex<Vec<Seen>>>,
        llm_gateway::credential::refreshing::Clock,
        tempfile::TempDir,
    );

    async fn limited(limits: &str) -> Limited {
        limited_with(limits, None).await
    }

    /// `ratelimit_dir` を省くと、秘密の置き場の下の `ratelimit` に数を置く。
    async fn limited_with(limits: &str, ratelimit_dir: Option<&std::path::Path>) -> Limited {
        let (upstream, seen) = fake_upstream().await;
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(
            secrets.path().join("ex.json"),
            r#"{"type":"static","payload":{"value":"sk"}}"#,
        )
        .unwrap();
        let config: llm_gateway::Config = toml::from_str(&format!(
            "[ratelimit]\ndir = \"{}\"\n[secret_store]\ntype = \"file\"\ndir = \"{}\"\n[secrets.ex]\nlimits = {limits}\n[upstreams.u]\nurl = \"{upstream}\"\nsecret = \"ex\"\nauth = \"bearer\"\nallow = [\"GET /a\"]\n[ns.default]\nauth_token = \"{TOKEN}\"\n[ns.default.allow]\nu = [\"GET /a\"]\n",
            ratelimit_dir
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| secrets.path().join("ratelimit"))
                .display(),
            secrets.path().display()
        ))
        .unwrap();
        config.validate().unwrap();
        // 2026-09-24T10:15:00Z。窓の途中から始め、残り秒を読めるようにする。
        let clock = llm_gateway::credential::refreshing::Clock::fixed(1_790_158_500);
        let mut gateway = llm_gateway::Gateway::new(&config, crate::tests::StaticStore).unwrap();
        gateway.set_passthrough_clock(clock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = super::router(Arc::new(gateway));
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        (format!("http://{addr}"), seen, clock, secrets)
    }

    /// 60 本 / 分の宣言で 61 本目は 429。残量と `Retry-After` は gateway 自身の値で、
    /// 上流の同名ヘッダは落とす。窓が進めば戻る。
    #[tokio::test]
    async fn the_61st_request_in_a_minute_is_refused() {
        let (base, seen, clock, _dir) = limited(r#"[{ requests = 60, per = "minute" }]"#).await;
        let client = reqwest::Client::new();
        let get = || authed(client.get(format!("{base}/ns-default/u/a")));
        for n in 1..=60u64 {
            let resp = get().send().await.unwrap();
            assert_eq!(resp.status(), 201, "request {n}");
            assert_eq!(resp.headers()["x-ratelimit-limit"], "60");
            assert_eq!(
                resp.headers()["x-ratelimit-remaining"],
                (60 - n).to_string().as_str(),
                "the upstream's own value is replaced"
            );
            assert_eq!(resp.headers()["x-ratelimit-reset"], "60");
            assert!(
                resp.headers().get("retry-after").is_none(),
                "the upstream's is dropped"
            );
        }
        clock.set(1_790_158_500 + 45);
        let refused = get().send().await.unwrap();
        assert_eq!(refused.status(), 429);
        assert_eq!(refused.headers()["retry-after"], "15");
        assert_eq!(refused.headers()["x-ratelimit-remaining"], "0");
        assert_eq!(refused.headers()["x-ratelimit-reset"], "15");
        assert_eq!(seen.lock().unwrap().len(), 60, "the 61st never went out");

        clock.set(1_790_158_500 + 60);
        assert_eq!(
            get().send().await.unwrap().status(),
            201,
            "the next window opens"
        );
    }

    /// 枠で断ったことは、どのバケットかと一緒に知らせに載る。
    #[tokio::test]
    async fn a_rate_limited_refusal_is_announced() {
        let (upstream, _seen) = fake_upstream().await;
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(
            secrets.path().join("ex.json"),
            r#"{"type":"static","payload":{"value":"sk"}}"#,
        )
        .unwrap();
        let config: llm_gateway::Config = toml::from_str(&format!(
            "[secret_store]\ntype = \"file\"\ndir = \"{}\"\n[secrets.ex]\nlimits = [{{ requests = 1, per = \"hour\" }}]\n[upstreams.u]\nurl = \"{upstream}\"\nsecret = \"ex\"\nauth = \"bearer\"\nallow = [\"GET /a\"]\n[ns.default]\n",
            secrets.path().display()
        ))
        .unwrap();
        let gateway = llm_gateway::Gateway::new(&config, crate::tests::StaticStore).unwrap();
        let mut watching = gateway.events().subscribe();
        let ns_allow = [("u".to_owned(), vec!["GET /a".parse().unwrap()])].into();
        let headers = axum::http::HeaderMap::new();
        for _ in 0..2 {
            let _ = gateway
                .relay(llm_gateway::passthrough::Relay {
                    principal: llm_gateway::config::Principal {
                        ns: "default".into(),
                        subject: None,
                        kid: None,
                    },
                    ns_allow: &ns_allow,
                    upstream: "u",
                    method: axum::http::Method::GET,
                    path: "/a",
                    query: None,
                    headers: &headers,
                    body: futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>(
                    ),
                })
                .await;
        }
        let _first = watching.try_recv().unwrap();
        let json = serde_json::to_value(watching.try_recv().unwrap()).unwrap();
        assert_eq!(json["status"], 429);
        assert_eq!(json["refused"], "rate_limited");
        assert_eq!(json["bucket"], "hour");
        assert!(json["retry_after_secs"].as_u64().unwrap() >= 1, "{json}");
    }

    /// 日の枠: 他の書き手の数が読めなければ 503 で、上流には出さない。
    #[tokio::test]
    async fn an_unreadable_day_count_is_a_503() {
        let counts = tempfile::tempdir().unwrap();
        let (base, seen, _clock, _dir) =
            limited_with(r#"[{ requests = 100, per = "day" }]"#, Some(counts.path())).await;
        let get = || authed(reqwest::Client::new().get(format!("{base}/ns-default/u/a")));
        assert_eq!(get().send().await.unwrap().status(), 201);

        // 同じ秘密の、別の書き手のファイルを壊す。
        std::fs::write(counts.path().join("ex.other.json"), "{ broken").unwrap();
        let refused = get().send().await.unwrap();
        assert_eq!(refused.status(), 503);
        assert!(refused.headers().get("retry-after").is_some());
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the second one did not go out"
        );
    }

    /// 日の枠: 他の書き手のファイルが読めない (壊れた symlink) と 503 で、上流には出さない。
    #[cfg(unix)]
    #[tokio::test]
    async fn a_broken_count_link_is_a_503() {
        let counts = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            counts.path().join("gone"),
            counts.path().join("ex.other.json"),
        )
        .unwrap();
        let (base, seen, _clock, _dir) =
            limited_with(r#"[{ requests = 100, per = "day" }]"#, Some(counts.path())).await;
        let resp = authed(reqwest::Client::new().get(format!("{base}/ns-default/u/a")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// 日の枠: 自分の数を書けなければ 503 で、上流には出さない。
    #[tokio::test]
    async fn a_day_count_that_cannot_be_written_is_a_503() {
        let blocked = tempfile::NamedTempFile::new().unwrap();
        let (base, seen, _clock, _dir) =
            limited_with(r#"[{ requests = 100, per = "day" }]"#, Some(blocked.path())).await;
        let resp = authed(reqwest::Client::new().get(format!("{base}/ns-default/u/a")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 503);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// 秘密の id はファイル名になるので、許す文字の外は読み込みで断る。
    #[test]
    fn a_secret_id_is_checked_on_load() {
        for id in ["a/b", ".hidden", "a b"] {
            let config: llm_gateway::Config =
                toml::from_str(&format!("[secrets.\"{id}\"]\nlimits = []\n")).unwrap();
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("secret id"), "{id}: {err}");
        }
        let fine: llm_gateway::Config =
            toml::from_str("[secrets.\"a.b-c_d\"]\nlimits = []\n").unwrap();
        fine.validate().unwrap();
    }

    /// 予約名は行き先の名前にできない (読み込みで断る)。
    #[test]
    fn a_reserved_name_is_refused_on_load() {
        for name in ["v1", "llm-gateway", "llm", "a/b"] {
            let config: llm_gateway::Config = toml::from_str(&format!(
                "[upstreams.\"{name}\"]\nurl = \"https://x.test\"\nsecret = \"s\"\nauth = \"bearer\"\nallow = []\n"
            ))
            .unwrap();
            assert!(config.validate().is_err(), "{name}");
        }
    }

    /// 中継 1 本ごとに `passthrough` の知らせが流れる。クエリは載せない。
    #[tokio::test]
    async fn each_relay_is_announced() {
        let (upstream, _seen) = fake_upstream().await;
        let secrets = tempfile::tempdir().unwrap();
        std::fs::write(
            secrets.path().join("ex.json"),
            r#"{"type":"static","payload":{"value":"sk"}}"#,
        )
        .unwrap();
        let config: llm_gateway::Config = toml::from_str(&format!(
            "[secret_store]\ntype = \"file\"\ndir = \"{}\"\n[upstreams.u]\nurl = \"{upstream}\"\nsecret = \"ex\"\nauth = \"bearer\"\nallow = [\"GET /a\"]\n[ns.default]\n",
            secrets.path().display()
        ))
        .unwrap();
        let gateway = llm_gateway::Gateway::new(&config, crate::tests::StaticStore).unwrap();
        let mut watching = gateway.events().subscribe();
        let headers = axum::http::HeaderMap::new();
        let body = futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>();
        let resp = gateway
            .relay(llm_gateway::passthrough::Relay {
                principal: llm_gateway::config::Principal {
                    ns: "default".into(),
                    subject: None,
                    kid: None,
                },
                ns_allow: &[("u".to_owned(), vec!["GET /a".parse().unwrap()])].into(),
                upstream: "u",
                method: axum::http::Method::GET,
                path: "/a",
                query: Some("secret=1"),
                headers: &headers,
                body,
            })
            .await
            .unwrap();
        assert_eq!(resp.response.status(), 201);
        let notice = watching.try_recv().unwrap();
        assert_eq!(notice.name(), "passthrough");
        let json = serde_json::to_value(&notice).unwrap();
        assert_eq!(json["upstream"], "u");
        assert_eq!(json["path"], "/a");
        assert_eq!(json["status"], 201);
        assert_eq!(json["secret"], "ex");
        assert!(!json.to_string().contains("secret=1"), "{json}");
    }
}

#[cfg(test)]
mod jwt_tests {
    use super::tests::serve;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use ed25519_dalek::{Signer as _, SigningKey};
    use serde_json::{Value, json};

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn sign(key: &SigningKey, header: &Value, claims: &Value) -> String {
        let head = B64.encode(serde_json::to_vec(header).unwrap());
        let body = B64.encode(serde_json::to_vec(claims).unwrap());
        let input = format!("{head}.{body}");
        format!(
            "{input}.{}",
            B64.encode(key.sign(input.as_bytes()).to_bytes())
        )
    }

    fn good() -> String {
        sign(
            &key(),
            &json!({"alg": "EdDSA", "kid": "mbp-2026-09"}),
            &json!({"sub": "kawaz-mbp", "exp": now() + 3600, "iat": now()}),
        )
    }

    /// 設定と、その `keys_file` が指す鍵束。鍵束は返した `TempDir` が生きている間だけある。
    fn config() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("claude.jwks.jsonl");
        std::fs::write(
            &ring,
            gateway_core::ns::jwt::private_jwk("mbp-2026-09", &key()).to_string(),
        )
        .unwrap();
        let text = format!(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5"]

[ns.claude]
auth = "jwt"
max_ttl = "1d"
keys_file = "{}"

[ns.claude.allow]
nothing = ["GET /x"]
"#,
            ring.display()
        );
        (dir, text)
    }

    /// 設定から読んだ `jwt` の ns は、署名した token の主体 (sub / kid) を返す。
    #[test]
    fn the_configured_namespace_yields_the_principal() {
        let (_ring, config) = config();
        let config: llm_gateway::Config = toml::from_str(&config).unwrap();
        config.validate().unwrap();
        let ns = config.namespace("claude").unwrap();
        assert_eq!(
            ns.auth
                .verify("claude", Some(&format!("Bearer {}", good()))),
            llm_gateway::config::Authorization::Accepted(llm_gateway::config::Principal {
                ns: "claude".into(),
                subject: Some("kawaz-mbp".into()),
                kid: Some("mbp-2026-09".into()),
            })
        );
    }

    /// Claude Code の疎通確認 (`/api/hello` の GET / HEAD) は token 無しで 200。
    /// 他の口と他の動詞は従来どおり認証を求め、無い namespace は 404。
    #[tokio::test]
    async fn the_client_probe_needs_no_token() {
        let (_ring, config) = config();
        let base = serve(&config).await;
        let client = reqwest::Client::new();

        let head = client
            .head(format!("{base}/ns-claude/api/hello"))
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), 200);
        let get = client
            .get(format!("{base}/ns-claude/api/hello"))
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), 200);
        assert!(get.bytes().await.unwrap().is_empty());

        let messages = client
            .post(format!("{base}/ns-claude/v1/messages"))
            .json(&json!({"model": "claude-opus-5", "max_tokens": 1, "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(messages.status(), 401);
        let models = client
            .get(format!("{base}/ns-claude/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(models.status(), 401);
        let other_verb = client
            .post(format!("{base}/ns-claude/api/hello"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            other_verb.status(),
            401,
            "other verbs go to the relay, which checks the token"
        );

        let unknown = client
            .head(format!("{base}/ns-nope/api/hello"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), 404);
    }

    /// jwt で通った相手は、転送の知らせに `subject` / `kid` として載る。
    #[tokio::test]
    async fn the_request_notice_names_the_subject() {
        let (upstream, _seen) = super::tests::recording_upstream().await;
        let (_ring, text) = config();
        let config: llm_gateway::Config =
            toml::from_str(&text.replace("http://127.0.0.1:9", &upstream)).unwrap();
        let gateway = std::sync::Arc::new(
            llm_gateway::Gateway::new(&config, crate::tests::StaticStore).unwrap(),
        );
        gateway.refresh_models().await;
        let mut watching = gateway.events().subscribe();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = super::router(std::sync::Arc::clone(&gateway));
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });
        let _ = reqwest::Client::new()
            .post(format!("http://{addr}/ns-claude/v1/messages"))
            .bearer_auth(good())
            .json(&json!({"model": "claude-opus-5", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        let notice = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let notice = watching.recv().await.unwrap();
                if notice.request().is_some() {
                    return notice;
                }
            }
        })
        .await
        .unwrap();
        let json = serde_json::to_value(&notice).unwrap();
        assert_eq!(json["subject"], "kawaz-mbp");
        assert_eq!(json["kid"], "mbp-2026-09");
    }

    /// LLM 経路でも中継でも、署名した token は通り、そうでないものは理由を区別
    /// せずに 401 (`WWW-Authenticate: Bearer error="invalid_token"`)。
    #[tokio::test]
    async fn a_signed_token_passes_and_the_rest_get_the_same_401() {
        let (_ring, config) = config();
        let base = serve(&config).await;
        let client = reqwest::Client::new();
        let models = |token: &str| {
            client
                .get(format!("{base}/ns-claude/v1/models"))
                .bearer_auth(token)
                .send()
        };
        assert_eq!(models(&good()).await.unwrap().status(), 200);

        let other_key = SigningKey::from_bytes(&[8; 32]);
        let mut tampered: Vec<String> = good().split('.').map(str::to_owned).collect();
        tampered[1] =
            B64.encode(serde_json::to_vec(&json!({"sub": "root", "exp": now() + 3600})).unwrap());
        let bad = [
            sign(
                &key(),
                &json!({"alg": "EdDSA", "kid": "mbp-2026-09"}),
                &json!({"sub": "kawaz-mbp", "exp": now() - 3600}),
            ),
            sign(
                &key(),
                &json!({"alg": "EdDSA", "kid": "unknown"}),
                &json!({"sub": "kawaz-mbp", "exp": now() + 3600}),
            ),
            sign(
                &key(),
                &json!({"alg": "RS256", "kid": "mbp-2026-09"}),
                &json!({"sub": "kawaz-mbp", "exp": now() + 3600}),
            ),
            sign(
                &key(),
                &json!({"alg": "EdDSA", "kid": "mbp-2026-09"}),
                &json!({"sub": "kawaz-mbp", "exp": now() + 3 * 86_400}),
            ),
            sign(
                &other_key,
                &json!({"alg": "EdDSA", "kid": "mbp-2026-09"}),
                &json!({"sub": "kawaz-mbp", "exp": now() + 3600}),
            ),
            tampered.join("."),
        ];
        let mut bodies = std::collections::BTreeSet::new();
        for token in &bad {
            let resp = models(token).await.unwrap();
            assert_eq!(resp.status(), 401, "{token}");
            assert_eq!(
                resp.headers()["www-authenticate"],
                "Bearer error=\"invalid_token\""
            );
            bodies.insert(resp.text().await.unwrap());
        }
        assert_eq!(bodies.len(), 1, "every refusal reads the same: {bodies:?}");

        // 中継の経路でも同じ検査が効く (通れば allowlist の判定まで進んで 404)。
        let relay = |token: &str| {
            client
                .get(format!("{base}/ns-claude/nothing/x"))
                .bearer_auth(token)
                .send()
        };
        assert_eq!(relay(&good()).await.unwrap().status(), 404);
        assert_eq!(relay(&bad[0]).await.unwrap().status(), 401);
    }
}

#[cfg(test)]
mod sessions_tests {
    use super::tests::serve;
    use super::*;
    use llm_gateway::cache::keepalive::Kept;
    use llm_gateway::cache::keepalive::store::Store;

    /// 答えに出てはならない本文の目印。
    const KEPT_BODY_TEXT: &str = "the conversation itself must not leak";

    /// 会話の状態を問う gateway。`[stats] dir` を `dir` に向け (控えの置き場は
    /// その下の `keepalive/`)、面 `default` と `other` はどちらも `m` を
    /// `a` (認証情報 `main` を持つ) → `b` (持たない) の順に試す。
    async fn sessions_gateway(dir: &std::path::Path, kept: &[Kept]) -> String {
        let store = Store::new(dir);
        for kept in kept {
            assert!(store.save(kept), "the fixture is kept");
        }
        serve(&format!(
            r#"
[stats]
dir = "{dir}"

[credentials.main]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "main"
url = "http://127.0.0.1:9"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]

[[ns.other.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            dir = dir.display(),
        ))
        .await
    }

    /// 会話 `session` の系列 `prefix` の控え。起点 `since_ms` に実リクエストが
    /// 来た直後の形 (送り直しは 0 本、期間は 8 時間)。
    fn kept_at(session: &str, prefix: &str, ns: &str, since_ms: i64) -> Kept {
        Kept {
            session_id: session.to_owned(),
            prefix: prefix.to_owned(),
            ns: ns.to_owned(),
            model: "m".to_owned(),
            route: "a".to_owned(),
            body: json!({"messages": [{"role": "user", "content": KEPT_BODY_TEXT}]}),
            headers: vec![("anthropic-beta".to_owned(), KEPT_BODY_TEXT.to_owned())],
            path: "/v1/messages".to_owned(),
            query: None,
            shape: RequestShape::Messages,
            fires_at_ms: since_ms + 55 * 60 * 1000,
            expires_at_ms: since_ms + (60 * 60 - 30) * 1000,
            horizon_end_ms: since_ms + 8 * 60 * 60 * 1000,
            since_ms,
            count: 0,
            cache_notice: Some(format!("notice-{prefix}")),
        }
    }

    async fn get(url: String) -> reqwest::Response {
        reqwest::get(url).await.unwrap()
    }

    /// 1 つの会話の答えは控えの欄と経路を写した JSON で、本文は載らない。
    #[tokio::test]
    async fn a_session_answers_its_kept_series() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let base =
            sessions_gateway(dir.path(), &[kept_at("s-1", "2cf24dba", "default", since)]).await;

        let resp = get(format!("{base}/llm-gateway/sessions/s-1")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json; charset=utf-8"
        );
        let text = resp.text().await.unwrap();
        let answer: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(answer["session_id"], "s-1");
        let series = answer["series"].as_array().unwrap();
        assert_eq!(series.len(), 1);
        let one = &series[0];
        assert_eq!(one["prefix"], "2cf24dba");
        assert_eq!(one["ns"], "default");
        assert_eq!(one["model"], "m");
        assert_eq!(one["route"], "a");
        assert_eq!(one["cache_notice"], "notice-2cf24dba");
        assert_eq!(one["cache_since"], since);
        assert_eq!(one["cache_count"], 0);
        assert_eq!(one["next_keepalive_at"], since + 55 * 60 * 1000);
        assert_eq!(one["cache_expires_at"], since + (60 * 60 - 30) * 1000);
        for field in ["cache_until", "cache_until_count"] {
            assert!(one[field].is_number(), "{field} is always present: {one}");
        }
        assert_eq!(
            one["routes"],
            json!([
                {"route": "a", "credential": "main"},
                {"route": "b"},
            ]),
            "the routes this series tries, in order; a route without a credential omits the field"
        );
        assert!(
            !text.contains(KEPT_BODY_TEXT)
                && !text.contains("\"body\"")
                && !text.contains("\"headers\""),
            "the kept body and headers never appear in the answer: {text}"
        );
    }

    /// path の session_id は percent-decode した値で引く。
    #[tokio::test]
    async fn a_session_id_is_percent_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("s 1", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;

        let answer: Value = get(format!("{base}/llm-gateway/sessions/s%201"))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(answer["session_id"], "s 1");
        assert_eq!(answer["series"].as_array().unwrap().len(), 1, "{answer}");
    }

    /// 控えの無い会話は、エラーではなく空の系列で答える。
    #[tokio::test]
    async fn a_session_without_kept_series_answers_empty() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;

        let resp = get(format!("{base}/llm-gateway/sessions/s-2")).await;
        assert_eq!(resp.status(), 200);
        let answer: Value = resp.json().await.unwrap();
        assert_eq!(answer, json!({"session_id": "s-2", "series": []}));
    }

    /// 一覧は控えのある会話を並べ、`?ns=` でその面を通った系列だけに絞る。
    /// 系列を 1 つも持たなくなった会話は落ちる。
    #[tokio::test]
    async fn the_list_narrows_to_a_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let base = sessions_gateway(
            dir.path(),
            &[
                kept_at("s-1", "11111111", "default", since),
                kept_at("s-1", "22222222", "other", since + 1_000),
                kept_at("s-2", "33333333", "other", since + 2_000),
                kept_at("s-3", "44444444", "default", since + 3_000),
            ],
        )
        .await;

        let shape = |answer: Value| -> Vec<(String, Vec<String>)> {
            answer["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|session| {
                    (
                        session["session_id"].as_str().unwrap().to_owned(),
                        session["series"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|series| series["prefix"].as_str().unwrap().to_owned())
                            .collect(),
                    )
                })
                .collect()
        };
        let list = |query: &'static str| {
            let url = format!("{base}/llm-gateway/sessions{query}");
            async move {
                let resp = get(url).await;
                assert_eq!(resp.status(), 200);
                resp.json::<Value>().await.unwrap()
            }
        };

        let owned = |rows: &[(&str, &[&str])]| -> Vec<(String, Vec<String>)> {
            rows.iter()
                .map(|(session, prefixes)| {
                    (
                        (*session).to_owned(),
                        prefixes.iter().map(|p| (*p).to_owned()).collect(),
                    )
                })
                .collect()
        };

        assert_eq!(
            shape(list("").await),
            owned(&[
                ("s-3", &["44444444"]),
                ("s-2", &["33333333"]),
                ("s-1", &["22222222", "11111111"]),
            ]),
            "every conversation with a kept series, newest first"
        );
        assert_eq!(
            shape(list("?ns=default").await),
            owned(&[("s-3", &["44444444"]), ("s-1", &["11111111"])]),
            "only the series that went through `default`; s-2 has none left and drops out"
        );
        assert_eq!(
            shape(list("?ns=nowhere").await),
            owned(&[]),
            "a namespace no series went through leaves an empty list"
        );
    }

    /// gateway 自身の口なので namespace の下には生やさない (DR-0006)。
    #[tokio::test]
    async fn sessions_is_not_namespaced() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("x", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;

        for path in [
            "/ns-default/llm-gateway/sessions",
            "/ns-default/llm-gateway/sessions/x",
        ] {
            let resp = get(format!("{base}{path}")).await;
            assert_eq!(resp.status(), 404, "{path}");
        }
    }

    /// 呼び手はサーバで、ブラウザが直接読む使い方は無い (DR-0042 決定 4)。
    #[tokio::test]
    async fn sessions_does_not_allow_other_origins() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;

        for path in ["/llm-gateway/sessions", "/llm-gateway/sessions/s-1"] {
            let resp = get(format!("{base}{path}")).await;
            assert_eq!(resp.status(), 200, "{path}");
            assert!(
                resp.headers().get("access-control-allow-origin").is_none(),
                "{path}: {:?}",
                resp.headers()
            );
        }
    }

    /// 一覧の答えにも本文は載らない。
    #[tokio::test]
    async fn the_list_carries_no_body() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;

        let text = get(format!("{base}/llm-gateway/sessions"))
            .await
            .text()
            .await
            .unwrap();
        assert!(text.contains("2cf24dba"), "the series is listed: {text}");
        assert!(
            !text.contains(KEPT_BODY_TEXT)
                && !text.contains("\"body\"")
                && !text.contains("\"headers\""),
            "the kept body and headers never appear in the list: {text}"
        );
    }

    /// 読むだけの口で、書き込みの動詞は受けない (DR-0042 決定 5)。
    #[tokio::test]
    async fn sessions_answers_only_get() {
        let dir = tempfile::tempdir().unwrap();
        let base = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", "default", 1_785_600_000_000)],
        )
        .await;
        let client = reqwest::Client::new();

        for path in ["/llm-gateway/sessions", "/llm-gateway/sessions/s-1"] {
            for method in [reqwest::Method::POST, reqwest::Method::DELETE] {
                let resp = client
                    .request(method.clone(), format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 405, "{method} {path}");
            }
        }
        assert_eq!(
            get(format!("{base}/llm-gateway/sessions/s-1"))
                .await
                .json::<Value>()
                .await
                .unwrap()["series"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "a refused DELETE drops nothing"
        );
    }

    #[test]
    fn the_ns_query_is_read_decoded() {
        assert_eq!(requested_ns(None), None);
        assert_eq!(requested_ns(Some("")), None);
        assert_eq!(requested_ns(Some("days=3")), None);
        assert_eq!(
            requested_ns(Some("ns=personal")).as_deref(),
            Some("personal")
        );
        assert_eq!(requested_ns(Some("x=1&ns=a%2Db")).as_deref(), Some("a-b"));
    }
}

#[cfg(test)]
mod callers_tests {
    use super::tests::{StaticStore, captured_logs};
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use ed25519_dalek::Signer as _;
    use llm_gateway::caller_keys::{FetchJwks, Fetching};
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    const JWKS_URL: &str = "https://ccmsg.example/jwks.json";
    /// 呼び手が JWKS に載せている鍵の `kid` と種 (`signing_key(&[種; 32])`)。
    const KID: &str = "ccmsg-1";
    const SEED: u8 = 7;

    /// 署名を求める 7 つの口: (method, request line の path, `aud` に書く path)。
    const REQUIRED: [(&str, &str, &str); 7] = [
        (
            "GET",
            "/llm-gateway/sessions?ns=default",
            "/llm-gateway/sessions",
        ),
        (
            "GET",
            "/llm-gateway/sessions/s-1",
            "/llm-gateway/sessions/s-1",
        ),
        ("GET", "/llm-gateway/usage", "/llm-gateway/usage"),
        ("GET", "/llm-gateway/status", "/llm-gateway/status"),
        ("GET", "/llm-gateway/stats?days=1", "/llm-gateway/stats"),
        ("GET", "/llm-gateway/events", "/llm-gateway/events"),
        (
            "POST",
            "/llm-gateway/keepalive/pause",
            "/llm-gateway/keepalive/pause",
        ),
    ];

    /// 決まった JWKS を返す取得の口 (ネットワークに出ない)。
    struct Served(Vec<u8>);

    impl FetchJwks for Served {
        fn fetch<'a>(&'a self, _url: &'a url::Url) -> Fetching<'a> {
            let body = self.0.clone();
            Box::pin(async move { Ok(body) })
        }
    }

    fn jwks() -> Vec<u8> {
        let key = gateway_core::ns::jwt::signing_key(&[SEED; 32]).verifying_key();
        serde_json::to_vec(&json!({"keys": [gateway_core::ns::jwt::public_jwk(KID, &key)]}))
            .unwrap()
    }

    /// unit を立てる。`with_callers` なら `[callers.ccmsg]` を書き、鍵を取ってから待ち受ける。
    /// `[stats] dir` (控えと日次集計の置き場) は `dir`。
    async fn serve_callers(
        dir: &std::path::Path,
        with_callers: bool,
    ) -> (String, Arc<Gateway<StaticStore>>) {
        let callers = if with_callers {
            format!("[callers.ccmsg]\njwks_url = \"{JWKS_URL}\"\n")
        } else {
            String::new()
        };
        let config: llm_gateway::Config = toml::from_str(&format!(
            "[stats]\ndir = \"{}\"\n\n{callers}\n[ns.default]\n",
            dir.display()
        ))
        .unwrap();
        config.validate().unwrap();
        let mut gateway = Gateway::new(&config, StaticStore).unwrap();
        gateway.set_jwks_fetcher(Arc::new(Served(jwks())));
        gateway.fetch_caller_keys().await;
        let gateway = Arc::new(gateway);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serving = Arc::clone(&gateway);
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(serving).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        (base, gateway)
    }

    /// 鍵 `seed` で署名した compact JWS。
    fn sign_with(seed: u8, header: &Value, claims: &Value) -> String {
        let key = gateway_core::ns::jwt::signing_key(&[seed; 32]);
        let input = format!(
            "{}.{}",
            B64.encode(serde_json::to_vec(header).unwrap()),
            B64.encode(serde_json::to_vec(claims).unwrap())
        );
        format!(
            "{input}.{}",
            B64.encode(key.sign(input.as_bytes()).to_bytes())
        )
    }

    fn sign(header: &Value, claims: &Value) -> String {
        sign_with(SEED, header, claims)
    }

    /// JWKS の鍵 (`public_jwk`) は `alg: EdDSA` を持つので、header も `EdDSA`。
    fn header() -> Value {
        json!({"alg": "EdDSA", "typ": "request+jwt", "kid": KID})
    }

    /// 今署名した `aud` 宛ての claims (`exp` = `iat` + 10 秒)。
    fn claims(aud: &str) -> Value {
        let now = now_unix();
        json!({"iss": "ccmsg", "aud": aud, "iat": now, "exp": now + 10})
    }

    /// 正しく署名した token。
    fn signed(aud: &str) -> String {
        sign(&header(), &claims(aud))
    }

    async fn call(base: &str, method: &str, path: &str, token: Option<&str>) -> reqwest::Response {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut builder = reqwest::Client::new().request(method.clone(), format!("{base}{path}"));
        if method == reqwest::Method::POST {
            builder = builder.json(&json!({"session_id": "s-1"}));
        }
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        builder.send().await.unwrap()
    }

    /// 断り方。status と `WWW-Authenticate` の組 (RFC 6750 §3)。
    #[derive(Debug, Clone, Copy)]
    enum Refusal {
        /// Bearer の token が無い (`Authorization` が無い、Bearer 以外の方式): 401、error code 無し。
        Unsigned,
        /// token があって署名し直せば通りうる: 401、invalid_token。
        InvalidToken,
        /// token があって直さないと通らない: 400、invalid_request。
        InvalidRequest,
    }

    impl Refusal {
        fn status(self) -> u16 {
            match self {
                Self::Unsigned | Self::InvalidToken => 401,
                Self::InvalidRequest => 400,
            }
        }

        fn challenge(self) -> &'static str {
            match self {
                Self::Unsigned => "Bearer realm=\"llm-gateway\"",
                Self::InvalidToken => "Bearer realm=\"llm-gateway\", error=\"invalid_token\"",
                Self::InvalidRequest => "Bearer realm=\"llm-gateway\", error=\"invalid_request\"",
            }
        }
    }

    use Refusal::{InvalidRequest, InvalidToken, Unsigned};

    /// 断った応答の形 (status、`WWW-Authenticate`、本文) を確かめ、本文を返す。
    async fn refused(resp: reqwest::Response, refusal: Refusal, what: &str) -> String {
        assert_eq!(resp.status(), refusal.status(), "{what}");
        let challenge: Vec<_> = resp
            .headers()
            .get_all("www-authenticate")
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(challenge, [refusal.challenge()], "{what}");
        let message = match refusal {
            Unsigned | InvalidToken => CALLER_UNAUTHORIZED,
            InvalidRequest => CALLER_BAD_REQUEST,
        };
        let text = resp.text().await.unwrap();
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            body,
            json!({"type": "error", "error": {"type": "authentication_error", "message": message}}),
            "{what}"
        );
        text
    }

    /// `[callers]` を書いた unit では、7 つの口がどれも呼び手の署名を求める。
    /// 通るのは正しく署名した token だけで、401 は署名し直せば通りうるもの、
    /// 400 は直さないと通らないもの。
    #[tokio::test]
    async fn every_operations_endpoint_requires_a_signed_caller() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), true).await;

        for (n, (method, path, aud_path)) in REQUIRED.iter().enumerate() {
            let aud = format!("{method} {aud_path}");
            let what = |case: &str| format!("{case}: {method} {path}");

            let unsigned = call(&base, method, path, None).await;
            refused(unsigned, Unsigned, &what("unsigned")).await;

            let good = call(&base, method, path, Some(&signed(&aud))).await;
            assert_eq!(good.status(), 200, "{}", what("signed"));

            let other_path = signed(&format!("{method} /llm-gateway/self"));
            let resp = call(&base, method, path, Some(&other_path)).await;
            refused(resp, InvalidRequest, &what("aud of another path")).await;

            let now = now_unix();
            let expired = sign(
                &header(),
                &json!({"iss": "ccmsg", "aud": aud, "iat": now - 20, "exp": now - 10}),
            );
            let resp = call(&base, method, path, Some(&expired)).await;
            refused(resp, InvalidToken, &what("expired")).await;

            let jwt_typ = sign(
                &json!({"alg": "EdDSA", "typ": "JWT", "kid": KID}),
                &claims(&aud),
            );
            let resp = call(&base, method, path, Some(&jwt_typ)).await;
            refused(resp, InvalidRequest, &what("typ JWT")).await;

            let mut once = claims(&aud);
            once["jti"] = json!(format!("jti-{n}"));
            let once = sign(&header(), &once);
            let first = call(&base, method, path, Some(&once)).await;
            assert_eq!(first.status(), 200, "{}", what("first jti"));
            let again = call(&base, method, path, Some(&once)).await;
            refused(again, InvalidToken, &what("reused jti")).await;
        }
    }

    /// 監督者とブラウザが問う口は、`[callers]` のある unit でも署名を求めない。
    #[tokio::test]
    async fn the_supervisor_and_browser_endpoints_stay_open() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), true).await;

        for path in [
            "/llm-gateway/healthz",
            "/llm-gateway/version",
            "/llm-gateway/self",
            "/llm-gateway/login",
        ] {
            let resp = call(&base, "GET", path, None).await;
            assert_eq!(resp.status(), 200, "{path}");
        }

        // login の残りの口も層に掛からず、handler が答える (設定に無い名前は 404、
        // 始めていない login の貼り付けは 400 の HTML)。
        let client = reqwest::Client::new();
        let start = client
            .get(format!("{base}/llm-gateway/login/nobody/start"))
            .send()
            .await
            .unwrap();
        let finish = client
            .post(format!("{base}/llm-gateway/login/nobody"))
            .form(&[("code", "code#state")])
            .send()
            .await
            .unwrap();
        for (resp, status, what) in [(start, 404, "login start"), (finish, 400, "login finish")] {
            assert_eq!(resp.status(), status, "{what}");
            assert!(
                resp.headers().get("www-authenticate").is_none(),
                "{what}: {:?}",
                resp.headers()
            );
            assert!(
                resp.headers()["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html"),
                "{what} is answered by the login handler"
            );
        }
    }

    /// `[callers]` の無い unit は確かめない。`Authorization` が無くても、読めない
    /// 値が付いていても通す。
    #[tokio::test]
    async fn a_unit_without_callers_does_not_look_at_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), false).await;

        for (method, path, _) in REQUIRED {
            for token in [None, Some("junk")] {
                let resp = call(&base, method, path, token).await;
                assert_eq!(resp.status(), 200, "{method} {path} with {token:?}");
            }
        }
    }

    /// 同じ unit の Router を Unix socket の口 (DR-0043 決定 7) でも出す。
    fn serve_unix(gateway: Arc<Gateway<StaticStore>>, path: &std::path::Path) {
        let socket = socket::OperationsSocket::bind(path).unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(
                socket,
                router_for(gateway, Transport::Unix).into_make_service(),
            )
            .await;
        });
    }

    /// 運用系の口に 1 つ送り、応答をヘッダまで受ける (CLI と同じ読み手 [`socket::request`]。
    /// `events` は流れ続けるので本文は読まない)。
    async fn over_unix(
        socket: &std::path::Path,
        method: &str,
        path: &str,
        json: Option<serde_json::Value>,
    ) -> axum::http::Response<axum::body::Body> {
        let request = axum::http::Request::builder().method(method).uri(path);
        let request = match json {
            Some(json) => request
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json.to_string())),
            None => request.body(axum::body::Body::empty()),
        };
        socket::request(socket, request.unwrap()).await.unwrap()
    }

    /// `[callers]` のある unit でも、Unix socket の口は署名を求めない。同じ unit の
    /// TCP の口は未署名を 401 で断ったまま。
    #[tokio::test]
    async fn the_unix_socket_serves_operations_without_a_signature() {
        let dir = tempfile::TempDir::new().unwrap();
        let (base, gateway) = serve_callers(dir.path(), true).await;
        let sock = dir.path().join("gw.sock");
        serve_unix(gateway, &sock);

        for path in [
            "/llm-gateway/usage",
            "/llm-gateway/sessions",
            "/llm-gateway/sessions/s-1",
            "/llm-gateway/events",
            "/llm-gateway/status",
            "/llm-gateway/stats?days=1",
        ] {
            let resp = over_unix(&sock, "GET", path, None).await;
            assert_eq!(resp.status(), 200, "unix socket: GET {path}");
            assert!(resp.headers().get("www-authenticate").is_none(), "{path}");

            let unsigned = call(&base, "GET", path, None).await;
            refused(unsigned, Unsigned, &format!("tcp: GET {path}")).await;
        }
        let pause = over_unix(
            &sock,
            "POST",
            "/llm-gateway/keepalive/pause",
            Some(json!({"session_id": "s-1"})),
        )
        .await;
        assert_eq!(pause.status(), 200, "unix socket: pause");

        // 署名の層が無いだけで、道筋は同じ (監督者の口も、転送の口も生えている)。
        let healthz = over_unix(&sock, "GET", "/llm-gateway/healthz", None).await;
        assert_eq!(healthz.status(), 200);
    }

    /// 運用系の口は namespace の下に生えない。署名の有無に関わらず 404 のまま。
    #[tokio::test]
    async fn operations_under_a_namespace_stay_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), true).await;

        for path in [
            "/ns-default/llm-gateway/sessions",
            "/ns-default/llm-gateway/usage",
            "/ns-default/llm-gateway/events",
        ] {
            let unsigned = call(&base, "GET", path, None).await;
            assert_eq!(unsigned.status(), 404, "unsigned {path}");
            let signed = call(&base, "GET", path, Some(&signed(&format!("GET {path}")))).await;
            assert_eq!(signed.status(), 404, "signed {path}");
        }
    }

    /// `aud` の path は request line の path そのもの (percent-encode されたまま) で、
    /// query を含めない。decode した path や query 付きの `aud` は 400。
    #[tokio::test]
    async fn the_audience_is_the_path_as_sent_without_the_query() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), true).await;
        let encoded = "/llm-gateway/sessions/s%201";

        let resp = call(
            &base,
            "GET",
            encoded,
            Some(&signed(&format!("GET {encoded}"))),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let answer: Value = resp.json().await.unwrap();
        assert_eq!(answer["session_id"], "s 1", "the handler still decodes");

        let decoded = signed("GET /llm-gateway/sessions/s 1");
        let resp = call(&base, "GET", encoded, Some(&decoded)).await;
        refused(resp, InvalidRequest, "a decoded path in aud").await;

        let with_query = signed("GET /llm-gateway/sessions?ns=default");
        let resp = call(
            &base,
            "GET",
            "/llm-gateway/sessions?ns=default",
            Some(&with_query),
        )
        .await;
        refused(resp, InvalidRequest, "the query in aud").await;

        let other_method = signed("POST /llm-gateway/sessions");
        let resp = call(&base, "GET", "/llm-gateway/sessions", Some(&other_method)).await;
        refused(resp, InvalidRequest, "another method in aud").await;

        // HEAD は `get` の口が受け、`aud` の method も `HEAD`。
        let head = call(
            &base,
            "HEAD",
            "/llm-gateway/usage",
            Some(&signed("HEAD /llm-gateway/usage")),
        )
        .await;
        assert_eq!(head.status(), 200, "HEAD signed as HEAD");
        let head = call(
            &base,
            "HEAD",
            "/llm-gateway/usage",
            Some(&signed("GET /llm-gateway/usage")),
        )
        .await;
        assert_eq!(head.status(), 400, "HEAD signed as GET");
        assert_eq!(
            head.headers()["www-authenticate"],
            "Bearer realm=\"llm-gateway\", error=\"invalid_request\""
        );
    }

    /// どの段で落ちても、応答は 401 / 400 ごとに同じ本文で、段の語を出さない。
    /// 段はログにだけ残る (method / path / 名乗った `iss` と一緒に)。
    #[tokio::test]
    async fn refusals_name_no_stage_and_the_log_does() {
        let logs = captured_logs();
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = serve_callers(dir.path(), true).await;
        let path = "/llm-gateway/sessions/stage-probe";
        let aud = format!("GET {path}");
        let now = now_unix();

        // 各段の token は `Authorization` の値ごと並べる (Bearer 以外の方式も試すため)。
        let bearer = |token: String| Some(format!("Bearer {token}"));
        let unauthorized = [
            (Unsigned, None),
            (Unsigned, Some("Basic dXNlcjpwYXNz".to_owned())),
            (Unsigned, Some("Bearer".to_owned())),
            (
                InvalidToken,
                bearer(sign(
                    &json!({"alg": "EdDSA", "typ": "request+jwt", "kid": "nobody"}),
                    &claims(&aud),
                )),
            ),
            (
                InvalidToken,
                bearer(sign_with(SEED + 1, &header(), &claims(&aud))),
            ),
            (
                InvalidToken,
                bearer(sign(
                    &header(),
                    &json!({"iss": "ccmsg", "aud": aud, "iat": now - 20, "exp": now - 10}),
                )),
            ),
        ];
        let bad_request = [
            "not-a-jwt".to_owned(),
            sign(
                &json!({"alg": "RS256", "typ": "request+jwt", "kid": KID}),
                &claims(&aud),
            ),
            signed("GET /llm-gateway/usage"),
            sign(
                &header(),
                &json!({"iss": "someone", "aud": aud, "iat": now, "exp": now + 10}),
            ),
            sign(
                &header(),
                &json!({"iss": "ccmsg", "aud": aud, "iat": now, "exp": now + 60}),
            ),
        ]
        .map(|token| (InvalidRequest, bearer(token)));
        for (status, cases) in [(401, &unauthorized[..]), (400, &bad_request[..])] {
            let mut bodies = std::collections::BTreeSet::new();
            for (refusal, authorization) in cases {
                let mut builder = reqwest::Client::new().get(format!("{base}{path}"));
                if let Some(authorization) = authorization {
                    builder = builder.header("authorization", authorization);
                }
                let resp = builder.send().await.unwrap();
                bodies.insert(refused(resp, *refusal, &format!("{authorization:?}")).await);
            }
            assert_eq!(bodies.len(), 1, "every {status} reads the same: {bodies:?}");
            let body = bodies.into_iter().next().unwrap();
            // 段の語 (`Reason` のログの語) と、段を言い当てる欄の名前。
            for stage in [
                "missing_authorization",
                "unknown_kid",
                "bad_signature",
                "expired",
                "alg_not_accepted",
                "aud_mismatch",
                "unknown_iss",
                "lifetime",
                "kid",
                "exp",
            ] {
                assert!(!body.contains(stage), "{status} names `{stage}`: {body}");
            }
        }

        let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let line = text
            .lines()
            .find(|l| {
                l.contains("refused an operations caller")
                    && l.contains(path)
                    && l.contains("unknown_kid")
            })
            .unwrap_or_else(|| panic!("the stage is logged:\n{text}"));
        assert!(line.contains("GET"), "{line}");
        assert!(line.contains("ccmsg"), "the claimed iss is logged: {line}");
    }

    /// `events` は繋ぐ時の 1 回だけ確かめる。token の `exp` を過ぎても、繋がった
    /// stream は流れ続ける (同じ token で繋ぎ直すと断られる)。
    #[tokio::test]
    async fn an_events_stream_outlives_its_token() {
        let dir = tempfile::tempdir().unwrap();
        let (base, gateway) = serve_callers(dir.path(), true).await;
        let path = "/llm-gateway/events";

        refused(
            call(&base, "GET", path, None).await,
            Unsigned,
            "unsigned events",
        )
        .await;

        // 繋ぐ時は秒の境界をまたいでも窓の内側に残る (3 秒) ようにし、繋いだ後に `exp` を
        // 過ぎさせる。
        let now = now_unix();
        let exp = now + 3;
        let token = sign(
            &header(),
            &json!({"iss": "ccmsg", "aud": format!("GET {path}"), "iat": exp - 10, "exp": exp}),
        );
        let mut watching = call(&base, "GET", path, Some(&token)).await;
        assert_eq!(watching.status(), 200);
        assert_eq!(
            watching.headers()["access-control-allow-origin"],
            "*",
            "the layer keeps the stream's own headers"
        );
        let events = Arc::clone(gateway.events());
        while events.watchers() == 0 {
            tokio::task::yield_now().await;
        }

        // Design rationale: `exp` は壁時計の秒で比べるので、壁時計がそこを過ぎるまで
        // 待つしかない (通知してくれる口は無い)。待つ長さは `exp` から決まる。
        let until_ms = exp * 1000 - now_unix_ms();
        if until_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(until_ms.unsigned_abs())).await;
        }
        refused(
            call(&base, "GET", path, Some(&token)).await,
            InvalidToken,
            "the same token after exp",
        )
        .await;

        events.publish(llm_gateway::events::CacheExpired::new(
            1_785_600_000_000,
            "s-1",
            "2cf24dba",
            "n-1",
        ));
        let mut text = String::new();
        while !text.contains("data:") {
            let chunk = watching.chunk().await.unwrap().expect("still streaming");
            text.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        assert!(text.contains("cache_expired"), "{text}");
    }
}
