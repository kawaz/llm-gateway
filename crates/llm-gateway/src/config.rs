//! 設定ファイル。
//!
//! 既定の置き場は `$XDG_CONFIG_HOME/llm-gateway/config.toml`。`--config` で
//! 別の場所を指せる。
//!
//! ```toml
//! [server]
//! listen = "127.0.0.1:11300"
//!
//! [store]
//! type = "file"
//! # dir 省略時は $XDG_STATE_HOME/llm-gateway/credentials
//!
//! [stats]
//! # dir 省略時は $XDG_STATE_HOME/llm-gateway/stats
//! # cache に乗らなかった request を研究用に取っておく量と期間 (0 で取らない)
//! uncached_keep = 50
//! uncached_days = 7
//! # 枠照会 API を聞く周期 (前の周期から流した credential だけ、0 で止める)
//! quota_poll_interval = "5m"
//!
//! # 認証情報の中身 (token 等) はここに書かない。store に置いた
//! # <key>.json を type と結びつけるだけ。
//! [credentials.claude-personal]
//! type = "claude_oauth"
//!
//! [credentials.bedrock]
//! type = "bedrock_api_key"
//!
//! [routes.claude-personal]
//! provider = "anthropic"
//! credential = "claude-personal"
//!
//! [routes.bedrock]
//! provider = "anthropic"
//! credential = "bedrock"
//! url = "https://bedrock-mantle.us-east-1.api.aws/anthropic"
//!
//! [routes.cpa]
//! provider = "anthropic"
//! url = "http://127.0.0.1:8317"
//!
//! # 何を公開し、どこへ流すかは namespace ごとに書く。`default` は
//! # `/v1/...` (namespace を書かないパス) が解決される先で、他と同じ書式。
//! # `auth_token` を書かないと誰も通れない。
//! [ns.default]
//! auth_token = "十分に長い乱数"
//!
//! [ns.default.filter]
//! exclude = ["claude-3-*"]
//!
//! # モデルごとに、使う認証情報を優先順に並べる。上から試す。
//! [[ns.default.routing]]
//! models = ["claude-fable-*"]
//! routes = ["bedrock", "claude-personal"]
//!
//! [[ns.default.routing]]
//! models = ["gpt-*"]
//! routes = ["cpa"]
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::metering::{Pricing, TokenKind};
use crate::{Error, Result};

use gateway_core::config::{extends, path_expand, xdg_dir};

pub(crate) mod duration;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: Server,

    #[serde(default)]
    pub store: Store,

    #[serde(default)]
    pub stats: Stats,

    /// 一時ダンプの歯止めと既定値 (DR-0038 決定 3)。ダンプを始める指定は持たない。
    #[serde(default)]
    pub dump: DumpConfig,

    /// upstream service status の取得と観測。
    #[serde(default)]
    pub status: StatusConfig,

    /// 認証情報の宣言。キーが store 内のファイル名 (`<key>.json`) になる。
    ///
    /// **全 namespace で共有する。** 同じアカウントを namespace ごとに
    /// 持つと、token の更新が競合するうえ何度もログインが要る。
    #[serde(default)]
    pub credentials: BTreeMap<String, CredentialSpec>,

    /// upstream へ出る経路。認証情報と話す API をここで組み合わせる。
    #[serde(default)]
    pub routes: BTreeMap<String, RouteSpec>,

    /// upstream への問い合わせ設定。
    ///
    /// これも共有。同じアカウントに namespace の数だけ聞きに行っても、
    /// 返ってくる一覧は同じ。
    #[serde(default)]
    pub discovery: Discovery,

    /// 起きたことの送り先 (DR-0012)。書かなければ送らない。
    #[serde(default)]
    pub webhook: Webhook,

    /// 運用系の口を読む呼び手 (DR-0043 決定 1)。キーは呼び手の名前。
    ///
    /// 1 つでも書いた unit は、署名を求める口で呼び手の署名した token を求める
    /// (決定 6)。読み直しで差し替えられる。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub callers: BTreeMap<String, Caller>,

    /// 無変換で中継する行き先 (DR-0030 §2)。`/ns-<ns>/<名前>/<rest>` で使う。
    ///
    /// 名前は既定で上流の FQDN を書く慣習で、任意のラベルも書ける。
    /// [`RESERVED_UPSTREAM_NAMES`] は URL の同じ段を gateway が使っているので
    /// 名前にできない。
    #[serde(default)]
    pub upstreams: BTreeMap<String, gateway_core::upstream::UpstreamSpec>,

    /// 中継に載せる固定の秘密の置き場 (DR-0030 §5)。
    #[serde(default)]
    pub secret_store: SecretStore,

    /// 固定の秘密ごとの宣言 (`[secrets.<id>]`、DR-0030 §3)。キーは秘密の id。
    ///
    /// 枠 (`limits`) はキーの持ち主と上流の約束なので、行き先でなく秘密の側に
    /// 書く (同じ秘密を 2 つの行き先で使っても枠は 1 つ)。
    #[serde(
        default,
        deserialize_with = "secret_specs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub secrets: BTreeMap<String, SecretSpec>,

    /// 日 / 月の枠の数の置き場 (DR-0030 §3)。
    #[serde(default)]
    pub ratelimit: RateLimitStore,

    /// thinking の署名が生成した account にしか効かないモデル (DR-0035 §1)。
    /// model の束縛 (生成した model でしか読めない) は全モデルに効くので、ここに
    /// 書くのは account の束縛だけ。
    ///
    /// upstream の性質で namespace ごとには変わらないので、最上位に 1 つ置く。
    /// 要素は routing / cache の `models` と同じパターンで、解決後のモデル名と
    /// 照合する。書けば既定を置き換え (DR-0013 の配列の規則)、`[]` で無効。
    #[serde(default = "default_account_bound_thinking")]
    pub account_bound_thinking: Vec<String>,

    /// thinking が跨ぐときの振る舞いの、各 namespace の既定 (DR-0035 §4)。
    /// namespace が自分で書けばそちらが勝つ。
    #[serde(default)]
    pub on_thinking_crossing: OnThinkingCrossing,

    /// 名前空間。`/ns-<名前>/v1/messages` で使い分ける。
    ///
    /// 何を隠すか・どう振り分けるか・短い名前をどうするかは、使う人ごとに
    /// 違う。そこだけ分ける。
    ///
    /// `default` も特別扱いしない。namespace を書かないパス (`/v1/...`) は
    /// `default` に解決されるので、`[ns.default]` を書かなければ `/v1/...` は
    /// 404 になる (DR-0006)。
    #[serde(default, rename = "ns")]
    pub namespaces: BTreeMap<String, Namespace>,
}

/// 1 つの名前空間。使う人ごとに変えたいものだけを持つ。
///
/// 設定ファイルでは認証を方式名 (`auth`) と方式ごとの欄の平置きで書く。読み込みで
/// [`NamespaceRepr`] を経て、方式と欄の食い違いを断りつつ [`NsAuth`] に畳む。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(try_from = "NamespaceRepr", into = "NamespaceRepr")]
pub struct Namespace {
    /// 公開するモデルの絞り込み。
    ///
    /// upstream から取れる一覧をそのまま出すと古い世代まで並ぶので、
    /// ここで隠す。`claude-opus-4*` のように書ける。
    pub filter: Filter,

    /// モデルごとの経路。パターンで書ける。
    ///
    /// 上から順に照合し、最初に当たったものを使う。書かれていないモデルは
    /// `credentials` の宣言順に試す。
    pub routing: Vec<RoutingRule>,

    /// モデルと呼び出し元ごとの prompt cache 戦略。
    pub cache: Vec<CacheRule>,

    /// 短い名前。値はパターンで、当たるもののうち一番新しいものに向く。
    /// 別の短い名前を指してもよい。
    pub aliases: BTreeMap<String, String>,

    /// この namespace を使うのに要るトークン。
    ///
    /// クライアントの `Authorization` をこれと突き合わせる。**書かなければ
    /// 誰でも通す** (DR-0006)。手前 (tailnet / リバースプロキシ) で境界を
    /// 引く運用では、ここで二重に認証を求める意味がないうえ、クライアントに
    /// トークンを持たせること自体が邪魔になる (Claude Code は
    /// `ANTHROPIC_AUTH_TOKEN` があるとサブスクとしての振る舞いをやめる)。
    pub auth: NsAuth,

    /// この namespace が中継で使ってよい行き先と `METHOD パス` (DR-0030 §4)。
    ///
    /// キーは `[upstreams.<name>]` の名前。**書かなければ中継を何も通さない**。
    /// 行き先の側の `allow` (その API で使ってよい endpoint) とは別の問いで、
    /// 両方を通ったものだけが上流へ出る。LLM 経路 (`/v1/...`) には効かない。
    pub allow: BTreeMap<String, Vec<gateway_core::upstream::Allow>>,

    /// この namespace で使う経路。空なら全部。
    ///
    /// 面ごとに upstream を分けたいときに絞る。
    pub routes: Vec<String>,

    /// Messages API の思考表示方法を強制する。
    pub thinking_display: Option<ThinkingDisplay>,

    /// thinking を運ぶ 1 本が、履歴の thinking を読めない先 (別 model、account
    /// 束縛の model なら別 account) へ跨ぐときの振る舞い (DR-0035 §4)。
    /// 推論の連続性と可用性のどちらを取るかは使う側の方針なので namespace に
    /// 置く。書かなければ最上位の値。
    pub on_thinking_crossing: Option<OnThinkingCrossing>,
}

/// 認証の方式名 (`auth = "..."`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    Token,
    Jwt,
}

/// `90d` / `12h` / `30m` / `45s` の長さを秒に直す。
pub fn parse_duration_secs(raw: &str) -> std::result::Result<i64, String> {
    let hint = || {
        format!(
            "`{raw}` is not a duration; write a whole number with d / h / m / s (for example `180d`)"
        )
    };
    let (number, unit) = raw.trim().split_at(raw.trim().len().saturating_sub(1));
    let n: i64 = number.parse().map_err(|_| hint())?;
    let scale = match unit {
        "d" => 86_400,
        "h" => 3600,
        "m" => 60,
        "s" => 1,
        _ => return Err(hint()),
    };
    if n <= 0 {
        return Err(hint());
    }
    n.checked_mul(scale).ok_or_else(hint)
}

/// 秒を読み戻せる長さの書き方にする (割り切れる最大の単位)。
pub fn format_duration_secs(secs: i64) -> String {
    for (unit, scale) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if secs % scale == 0 {
            return format!("{}{unit}", secs / scale);
        }
    }
    format!("{secs}s")
}

/// [`Namespace`] の設定ファイル上の形。認証は平置きの欄で持つ。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceRepr {
    #[serde(default)]
    filter: Filter,
    #[serde(default)]
    routing: Vec<RoutingRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cache: Vec<CacheRule>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
    /// 認証の方式。省けば `auth_token` の有無で決まる (有れば `token`、無ければ無検査)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth: Option<AuthKind>,
    /// `token` 方式の合言葉。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_token: Option<String>,
    /// `jwt` 方式の秘密鍵を含む鍵束ファイル。
    #[serde(
        default,
        with = "path_expand::serde_opt_path",
        skip_serializing_if = "Option::is_none"
    )]
    keys_file: Option<PathBuf>,
    #[serde(default, skip_serializing)]
    keys: Option<toml::Value>,
    /// `jwt` 方式で受ける寿命の上限 (`400d` など)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_ttl: Option<String>,
    /// `jwt` 方式で、書いたら一致を要求する `iss`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iss: Option<String>,
    /// `jwt` 方式で、書いたら含まれることを要求する `aud`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    /// `jwt` 方式で、gateway が自動の鍵を入れ替える周期 (DR-0037 §10)。省けば 7 日。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_rotation: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    allow: BTreeMap<String, Vec<gateway_core::upstream::Allow>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thinking_display: Option<ThinkingDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_thinking_crossing: Option<OnThinkingCrossing>,
}

impl TryFrom<NamespaceRepr> for Namespace {
    type Error = String;

    fn try_from(r: NamespaceRepr) -> std::result::Result<Self, String> {
        if r.keys.is_some() {
            return Err("`keys` is replaced by `keys_file`; move the keys into a jsonl file (see docs/runbooks/ns-auth-jwt-rotation.md)".to_owned());
        }
        let jwt_fields = r.keys_file.is_some()
            || r.max_ttl.is_some()
            || r.iss.is_some()
            || r.aud.is_some()
            || r.key_rotation.is_some();
        let auth = match (r.auth, r.auth_token) {
            (Some(AuthKind::Jwt), Some(_)) => {
                return Err("auth = \"jwt\" does not use `auth_token`; remove it".to_owned());
            }
            (Some(AuthKind::Jwt), None) => NsAuth::Jwt(jwt_auth(
                r.keys_file,
                r.max_ttl,
                r.iss,
                r.aud,
                r.key_rotation,
            )?),
            (_, _) if jwt_fields => {
                return Err(
                    "`keys_file` / `max_ttl` / `iss` / `aud` / `key_rotation` belong to auth = \"jwt\"; add it or remove them"
                        .to_owned(),
                );
            }
            (None, None) => NsAuth::Open,
            (None | Some(AuthKind::Token), Some(token)) => NsAuth::Token(token),
            (Some(AuthKind::Token), None) => {
                return Err("auth = \"token\" needs `auth_token`".to_owned());
            }
        };
        Ok(Self {
            filter: r.filter,
            routing: r.routing,
            cache: r.cache,
            aliases: r.aliases,
            auth,
            allow: r.allow,
            routes: r.routes,
            thinking_display: r.thinking_display,
            on_thinking_crossing: r.on_thinking_crossing,
        })
    }
}

/// `jwt` 方式の欄を検証済みの設定に畳む。
fn jwt_auth(
    keys_file: Option<PathBuf>,
    max_ttl: Option<String>,
    iss: Option<String>,
    aud: Option<String>,
    key_rotation: Option<String>,
) -> std::result::Result<gateway_core::ns::jwt::JwtAuth, String> {
    use gateway_core::ns::jwt;
    let path = keys_file.ok_or(
        "auth = \"jwt\" needs `keys_file` (one JWK per line, as `llm-gateway auth keygen` writes)",
    )?;
    let max_ttl = max_ttl.ok_or("auth = \"jwt\" needs `max_ttl` (for example `180d`)")?;
    let key_rotation_secs = match key_rotation {
        None => jwt::DEFAULT_KEY_ROTATION_SECS,
        Some(raw) => {
            let secs = parse_duration_secs(&raw).map_err(|e| format!("key_rotation: {e}"))?;
            if secs < jwt::MIN_KEY_ROTATION_SECS {
                return Err(format!(
                    "key_rotation `{raw}` is shorter than 1h; write 1h or longer"
                ));
            }
            secs
        }
    };
    let mut auth = jwt::JwtAuth::from_file(
        path,
        parse_duration_secs(&max_ttl).map_err(|e| format!("max_ttl: {e}"))?,
        iss,
        aud,
    )?;
    auth.key_rotation_secs = key_rotation_secs;
    Ok(auth)
}

impl From<Namespace> for NamespaceRepr {
    fn from(n: Namespace) -> Self {
        let (mut keys_file, mut max_ttl, mut iss, mut aud, mut key_rotation) =
            (None, None, None, None, None);
        let (auth, auth_token) = match n.auth {
            NsAuth::Open => (None, None),
            NsAuth::Token(token) => (None, Some(token)),
            NsAuth::Jwt(jwt) => {
                keys_file = jwt.ring.path().map(Path::to_path_buf);
                max_ttl = Some(format_duration_secs(jwt.max_ttl_secs));
                key_rotation = (jwt.key_rotation_secs
                    != gateway_core::ns::jwt::DEFAULT_KEY_ROTATION_SECS)
                    .then(|| format_duration_secs(jwt.key_rotation_secs));
                (iss, aud) = (jwt.iss, jwt.aud);
                (Some(AuthKind::Jwt), None)
            }
        };
        Self {
            filter: n.filter,
            routing: n.routing,
            cache: n.cache,
            aliases: n.aliases,
            auth,
            auth_token,
            keys_file,
            keys: None,
            max_ttl,
            iss,
            aud,
            key_rotation,
            allow: n.allow,
            routes: n.routes,
            thinking_display: n.thinking_display,
            on_thinking_crossing: n.on_thinking_crossing,
        }
    }
}

/// 公式の Preserved thinking の「Accounts and cloud platforms」に挙がっている、
/// thinking block が生成した account (と linked な account) でしか効かないモデル
/// (2026-12-22 確認)。他の account では API が黙って block を捨てる。
///
/// 1 モデルにつき呼び名と `<呼び名>-*` の 2 つを書く。`-*` は日付付きの形
/// (`claude-haiku-5-5-20261001` の類) を拾うためで、料金表 (`preset::pricing`) と
/// 同じ書き方。`claude-haiku-5-5*` と書かないのは、`claude-haiku-5-50` のような
/// 隣の名前まで拾うから。
fn default_account_bound_thinking() -> Vec<String> {
    [
        "claude-fable-5-2",
        "claude-fable-5-2-*",
        "claude-mythos-5-2",
        "claude-mythos-5-2-*",
        "claude-opus-5-6",
        "claude-opus-5-6-*",
        "claude-sonnet-5-6",
        "claude-sonnet-5-6-*",
        "claude-sonnet-5-5",
        "claude-sonnet-5-5-*",
        "claude-haiku-5-5",
        "claude-haiku-5-5-*",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// thinking が跨ぐときの振る舞い (DR-0035 §4)。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnThinkingCrossing {
    /// account 束縛の model では開始 account から移らず、全経路が締め出された時と
    /// 同じ 429 + `retry-after` を返す。model の跨ぎは client が選ぶので止めず、
    /// 本文はそのまま送る。
    Stay,
    /// 跨いでも本文はそのままで、履歴の thinking は API が捨てるのに任せる。
    #[default]
    DropThinking,
    /// 跨いだ session は以後 thinking を assistant の text にして送る。
    ThinkingAsText,
}

/// Messages API の思考表示方法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    Summarized,
    Omitted,
}

impl ThinkingDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Omitted => "omitted",
        }
    }
}

/// 公開するモデルの絞り込み。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    /// 隠すモデル。`claude-opus-4*` のようにパターンで書ける。
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// 同じ優先度で試す経路。
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum RouteGroup {
    /// 1 経路だけのグループ。
    One(RouteEntry),
    /// 7 日枠のリセットが近い順に試す同格の経路。
    Equal(Vec<RouteEntry>),
}

/// 配列なら同格グループ、それ以外は 1 経路。
///
/// Design rationale: `#[serde(untagged)]` で書けるが、それだと中で起きた
/// 失敗が全部「どの変種にも当てはまらない」に潰れる。設定の書き損じは人が
/// 直すものなので、`step` が読めないのか経路名が抜けているのかが分かる
/// 必要がある。形を先に見てから 1 つの変種へ落とす。
impl<'de> Deserialize<'de> for RouteGroup {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = toml::Value::deserialize(deserializer)?;
        if let toml::Value::Array(items) = value {
            return items
                .into_iter()
                .map(|item| RouteEntry::from_value(item).map_err(serde::de::Error::custom))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map(Self::Equal);
        }
        RouteEntry::from_value(value)
            .map(Self::One)
            .map_err(serde::de::Error::custom)
    }
}

impl RouteGroup {
    fn entries(&self) -> impl Iterator<Item = &RouteEntry> {
        match self {
            Self::One(entry) => std::slice::from_ref(entry).iter(),
            Self::Equal(entries) => entries.iter(),
        }
    }

    fn routes(&self) -> impl Iterator<Item = &str> {
        self.entries().map(RouteEntry::name)
    }
}

/// 経路 1 本の書き方。名前だけでも、属性を付けた table でもよい。
///
/// DR-0015 が「グループ位置に table も書ける形を後から**追加**できる」と
/// した枠 — 文字列と table は形が重ならないので、既存の書き方はそのまま
/// 読める。**同格グループの中でも同じように書ける** (DR-0019 §1)。
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum RouteEntry {
    /// 名前だけ。
    Named(String),
    /// 属性を付けた 1 経路。
    Attributed(Box<AttributedRoute>),
}

impl RouteEntry {
    /// 文字列なら名前だけ、table なら属性つき。
    fn from_value(value: toml::Value) -> Result<Self> {
        match value {
            toml::Value::String(name) => Ok(Self::Named(name)),
            toml::Value::Table(_) => value
                .try_into()
                .map(|route| Self::Attributed(Box::new(route)))
                .map_err(|e| Error::Config(format!("this route is not readable: {e}"))),
            other => Err(Error::Config(format!(
                "a route is written as a name or a table, but this is {}",
                other.type_str()
            ))),
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::Attributed(route) => &route.route,
        }
    }

    fn pace_cap(&self) -> Option<PaceCap> {
        match self {
            Self::Named(_) => None,
            Self::Attributed(route) => route.pace_cap,
        }
    }
}

/// 属性を付けて書いた 1 経路。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttributedRoute {
    /// 経路の名前。
    pub route: String,
    /// 経過ぶんを超えて使わせない上限 (DR-0019)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace_cap: Option<PaceCap>,
}

/// 経過した時間ぶんを超えて枠を使わせない上限 (DR-0019)。
///
/// 窓の頭から測った経過を `step` 刻みの階段にし、その段まで使ってよい割合を
/// 予算にする。予算を超えた経路は**次の段に上がるまで**候補から外れる。
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PaceCap {
    /// 経過ぶんのうち使ってよい割合。既定は `"100%"` (按分線ちょうど)。
    ///
    /// **按分線を超える値は書けない** (`0%`〜`100%`)。この上限は借りる側が
    /// 貸す側のペースに食い込まないためのもので、先食いを許す方向は目的に
    /// 反する。`"80%"` のように手前で締める方向だけ書ける。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<Share>,
    /// 予算が増える刻み。既定は窓長の 1/14 (7 日枠なら 12 時間)。
    ///
    /// 刻まずに経過そのものを使うと予算が連続的に増え、上限際の経路が
    /// 「わずかに許可されては即使い切る」を繰り返す。段にすると、次に開く
    /// 時刻を先に言える。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<WindowSpan>,
    /// 使い切りの繰り上げ窓に入ったら、階段を解放するか (既定 `false`)。
    ///
    /// `true` にすると、同じ規則の `spend_down_within` の窓に入った時点で
    /// 上限の判定をやめ、リセットまでに残りを使い切らせる。リセット曜日が
    /// 都合のよい credential (週末に回るもの等) で選ぶ。
    ///
    /// 既定の `false` では最終段の端数が解放されないまま蒸発する。それが
    /// **保護**にあたる — 貸し手が営業時間中に使うかもしれない枠を、借り手が
    /// 最後まで食い尽くさない (DR-0019 §7)。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spend_down_release: bool,
}

/// `step` を書かなかったときの刻み (窓長に対する割合)。
///
/// 7 日枠で 12 時間。1 日 2 段なら、遅れを取り戻す粒度としても、無駄な
/// 締め出しを避ける粗さとしても実用的な範囲に収まる。
const DEFAULT_STEP: WindowSpan = WindowSpan::Ratio(Share(1.0 / 14.0));

/// 今この時点で使ってよい量と、それが次に増える時。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// 使ってよい割合 (使用率と同じ 0.0〜1.0 の尺度)。
    pub allowed: f64,
    /// 次に予算が増える時刻 (窓の頭からの経過秒)。
    pub next_step_at: i64,
}

impl PaceCap {
    /// 窓の頭から `elapsed` 秒の時点での予算。
    ///
    /// 予算 = (階段まで下ろした経過 / 窓長) × `ratio`。経過そのものではなく
    /// 段で測るので、同じ段にいる間は予算が動かない。
    pub fn budget(self, window_seconds: u64, elapsed: i64) -> Budget {
        let step = self.step.unwrap_or(DEFAULT_STEP).seconds_in(window_seconds);
        // 刻みが窓より細かく丸められて 0 になっても、段の概念は保つ。
        let step = step.max(1);
        let elapsed = elapsed.clamp(0, window_seconds as i64);
        let steps = elapsed / step;
        let ratio = self.ratio.unwrap_or_default().as_fraction();
        Budget {
            allowed: (steps * step) as f64 / window_seconds as f64 * ratio,
            next_step_at: (steps + 1).saturating_mul(step),
        }
    }
}

/// `"100%"` の形で書く割合。0 % 〜 100 % だけ。
///
/// 設定に出てくる割合はすべてこの書式にしてある。素の小数と混在すると、
/// 読むたびに単位を確かめることになる。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Share(f64);

impl Share {
    /// 0.0〜1.0 の小数として使う。
    pub fn as_fraction(self) -> f64 {
        self.0
    }
}

impl Default for Share {
    /// 書かなければ按分線ちょうど (`"100%"`)。
    fn default() -> Self {
        Self(1.0)
    }
}

impl std::str::FromStr for Share {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        let percent: f64 = text
            .strip_suffix('%')
            .ok_or_else(|| Error::Config(format!("`{text}` is not a percentage such as `100%`")))?
            .trim()
            .parse()
            .map_err(|_| Error::Config(format!("`{text}` is not a percentage such as `100%`")))?;
        if !(0.0..=100.0).contains(&percent) {
            return Err(Error::Config(format!(
                "`{text}` is outside the 0%-100% range"
            )));
        }
        Ok(Self(percent / 100.0))
    }
}

impl std::fmt::Display for Share {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}%", self.0 * 100.0)
    }
}

impl<'de> Deserialize<'de> for Share {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for Share {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// prompt cache の扱い。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheStrategy {
    #[default]
    Passthrough,
    None,
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
    /// 1h + 自送信で継ぎ足す (DR-0027)。
    ///
    /// 本文の扱いは `1h` と同じ。違うのは、会話が止まったときに **gateway が
    /// 最後に転送した本文をそのまま送り直して** cache を繋ぐこと。会話を
    /// 起こさないので、届け先も戻りも要らず、subagent にも当てられる。
    Keepalive,
}

impl CacheStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passthrough => "passthrough",
            Self::None => "none",
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
            Self::Keepalive => "keepalive",
        }
    }
}

/// 1 つの prompt cache 規則。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CacheRule {
    pub models: Vec<String>,
    #[serde(default)]
    pub main: CacheStrategy,
    #[serde(default)]
    pub sub: CacheStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_horizon: Option<KeepaliveHorizon>,
}

/// `keepalive_horizon` を書かなかったときに使う長さ。
///
/// 単価が分からないモデルでも同じ長さに落とす。1 日の作業のうち、ひと続きの
/// 範囲。
pub const DEFAULT_KEEPALIVE_HORIZON: Duration = Duration::from_secs(8 * 60 * 60);

/// 送り直し続ける上限の書き方 (DR-0024 §3)。
///
/// 時間で直接書く (`"12h"`) か、**分岐時間に対する比率**で書く (`0.3`)。
/// 分岐時間はモデルの単価で決まる — 1 時間 write が cache read の何倍かに
/// 送り直しの間隔 (55 分) を掛けたところで、送り直し続ける費用が再構築 1 回に
/// 追いつく。比率で書くと、単価の違うモデルに同じ判断基準を当てられる。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeepaliveHorizon {
    /// 時間で直接指定した長さ。
    Fixed(Duration),
    /// 分岐時間に対する比率。0 より大きい実数。
    Ratio(f64),
}

/// 送り直す間隔。分岐時間はこの間隔で ping を打ち続ける前提で決まる。
const KEEPALIVE_INTERVAL_SECS: f64 = 55.0 * 60.0;

impl KeepaliveHorizon {
    /// このモデルでの上限。比率指定で分岐時間が分からなければ `None`。
    pub fn resolve(self, pricing: Option<&Pricing>) -> Option<Duration> {
        match self {
            Self::Fixed(duration) => Some(duration),
            Self::Ratio(ratio) => Some(Self::breakeven(pricing)?.mul_f64(ratio)),
        }
    }

    /// このモデルの損益分岐時間 (DR-0024 §3)。
    ///
    /// 「送り直し続ける費用が、cache を作り直す費用に追いつく点」。プレフィックス
    /// 全量を 1 時間 write で書き直す費用を、同じ量の read (= 送り直し 1 回) で
    /// 割ると何回ぶんかが出る。両方とも単価表の実値を使い、input からの倍率では
    /// 起こさない。1 時間 write か cache read の単価を持たないモデル (TTL 別の
    /// 値付けを表に持たない upstream を含む) では `None`。
    pub fn breakeven(pricing: Option<&Pricing>) -> Option<Duration> {
        let rate = |kind: TokenKind| pricing?.rates.get(&kind).copied().filter(|usd| *usd > 0.0);
        let write = rate(TokenKind::input_cache_creation_1h())?;
        let read = rate(TokenKind::input_cache_read())?;
        let pings = write / read;
        Some(Duration::from_secs_f64(pings * KEEPALIVE_INTERVAL_SECS))
    }
}

impl<'de> Deserialize<'de> for KeepaliveHorizon {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Hours(String),
            Ratio(f64),
        }

        match Written::deserialize(deserializer)? {
            Written::Hours(text) => {
                let hours = text
                    .strip_suffix('h')
                    .and_then(|digits| digits.parse::<u64>().ok())
                    .filter(|hours| *hours > 0)
                    .ok_or_else(|| {
                        serde::de::Error::custom(format!(
                            "`{text}` is not a whole number of hours (for example `12h`), \
                             and a share of the break-even time is written as a number \
                             (for example 0.3)"
                        ))
                    })?;
                Ok(Self::Fixed(Duration::from_secs(hours * 60 * 60)))
            }
            Written::Ratio(ratio) if ratio > 0.0 => Ok(Self::Ratio(ratio)),
            Written::Ratio(ratio) => Err(serde::de::Error::custom(format!(
                "a share of the break-even time must be greater than 0, not {ratio}"
            ))),
        }
    }
}

impl Serialize for KeepaliveHorizon {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Fixed(duration) => {
                serializer.serialize_str(&format!("{}h", duration.as_secs() / 3600))
            }
            Self::Ratio(ratio) => serializer.serialize_f64(*ratio),
        }
    }
}

/// 1 つの振り分け規則。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingRule {
    /// 対象のモデル。パターンで書ける。
    pub models: Vec<String>,
    /// 使う経路を優先順に。内側の配列は同格の経路。
    pub routes: Vec<RouteGroup>,
    /// リセットがこれだけ手前まで迫った経路を先頭へ繰り上げる (DR-0018)。
    ///
    /// 書かなければ繰り上げない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_down_within: Option<WindowSpan>,
}

/// 枠の窓に対して測る幅。
///
/// 窓長に対する割合でも、絶対時間でも書ける。割合は窓長にスケールするので、
/// 周期の違う credential を 1 つの規則で扱える (DR-0018 §1)。使い切りの
/// 手前の幅 (`spend_down_within`) と、予算が増える刻み (`pace_cap.step`) が
/// 同じ「窓に対する幅」なので、書き方も 1 つにしてある。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowSpan {
    /// 窓長に対する割合。
    Ratio(Share),
    /// 窓長に依らない絶対の秒数。
    Absolute(u64),
}

impl WindowSpan {
    /// この窓長で測ったときの秒数。
    pub fn seconds_in(self, window_seconds: u64) -> i64 {
        let seconds = match self {
            Self::Ratio(ratio) => (window_seconds as f64 * ratio.as_fraction()) as u64,
            Self::Absolute(seconds) => seconds,
        };
        seconds.min(i64::MAX as u64) as i64
    }
}

impl std::str::FromStr for WindowSpan {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.ends_with('%') {
            return Ok(Self::Ratio(text.parse()?));
        }
        let duration = duration::parse(text).map_err(|_| {
            Error::Config(format!(
                "`{text}` is neither a percentage (`25%`) nor a duration (`40h`)"
            ))
        })?;
        Ok(Self::Absolute(duration.as_secs()))
    }
}

impl std::fmt::Display for WindowSpan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ratio(ratio) => write!(f, "{ratio}"),
            Self::Absolute(seconds) => {
                write!(f, "{}", duration::format(Duration::from_secs(*seconds)))
            }
        }
    }
}

impl<'de> Deserialize<'de> for WindowSpan {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Serialize for WindowSpan {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Discovery {
    /// 一覧を取り直す間隔 (秒)。
    #[serde(default = "default_refresh_secs")]
    pub refresh_secs: u64,
    /// 認証情報の更新を見に行く間隔 (秒)。
    ///
    /// `llm-gateway login` で認証情報を入れ直しても、一覧を取り直すまでは
    /// 失効中に消えたモデルが戻らない。次の `refresh_secs` を待つと最大 1 時間
    /// 経路が欠けたままになるので、更新に気づいた時点で取り直す。
    #[serde(default = "default_watch_secs")]
    pub watch_secs: u64,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            refresh_secs: default_refresh_secs(),
            watch_secs: default_watch_secs(),
        }
    }
}

fn default_refresh_secs() -> u64 {
    3600
}

fn default_watch_secs() -> u64 {
    60
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// 待ち受け先。
    ///
    /// 転送の口と、Caddy 越しに外の呼び手が読む運用系の口。運用者の CLI (`usage` /
    /// `stats` / `upstream status`) はここでなく [`Server::unix_path`] を読む
    /// (DR-0043 決定 7)。
    #[serde(default = "default_listen")]
    pub listen: String,

    /// この設定では待ち受けない。
    ///
    /// `--config` を省いて CLI を使うための設定 (`config.toml`) を置きたい
    /// ことがある。共通部分を土台にして (DR-0013) `listen` だけ書いておけば、
    /// `llm-gateway usage` が問い合わせ先を知れる。ただしその設定で
    /// `serve` を始めると、既に動いている面と待ち受け先を取り合う。
    ///
    /// **`listen` の意味は変わらない** — 「どこで待つか」ではなく「どこに
    /// いるか」を書いた欄として、`daemon status` の port の行などに使い続ける。
    #[serde(default)]
    pub disabled: bool,

    /// この設定を走らせる実行ファイル (DR-0028 決定 2)。
    ///
    /// `daemon add` が登録簿へ焼き込む値の元。書かなければ、登録した時点の
    /// 自分自身の絶対パスを使う。面ごとに別のビルドを走らせる (stable は
    /// brew、unstable は repo の build) 運用があるので、台ごとに指せる。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "path_expand::serde_opt_path"
    )]
    pub binary_path: Option<PathBuf>,

    /// 運用系の口を Unix domain socket でも出す先 (DR-0043 決定 7)。
    ///
    /// 運用者の CLI と curl が読む口で、`listen` と同じ Router を呼び手の署名の層なしで
    /// 出す。相手は socket ファイルの権限と peer の uid で決まる。書かなければ
    /// unit ごとの既定の置き場 ([`Server::unix_path`])。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "path_expand::serde_opt_path"
    )]
    pub unix: Option<PathBuf>,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            disabled: false,
            binary_path: None,
            unix: None,
        }
    }
}

impl Server {
    /// unit `unit` の運用系の口。書かれていなければ制御口の隣
    /// (`$XDG_STATE_HOME/llm-gateway/daemon/http/<unit>.sock`)。
    ///
    /// 既定が unit の名前で決まるのは、1 つの設定を土台 (`extends`) にして 2 台を
    /// 走らせても socket を取り合わないため。台と CLI は同じ規則でここを引く。
    pub fn unix_path(&self, unit: &str) -> PathBuf {
        self.unix.clone().unwrap_or_else(|| {
            gateway_core::daemon::protocol::operations_path(
                &crate::daemon::protocol::operations_dir(),
                unit,
            )
        })
    }

    /// 書かれた `unix` を確かめる (設定を読む時)。既定の path は unit の名前で決まるので
    /// ここでは見ず、名前が分かる所 (`daemon add` / `daemon run`) が
    /// [`Server::check_unix_for`] で見る。
    fn check_unix(&self) -> Result<()> {
        match &self.unix {
            Some(path) => check_socket_path(path, "[server] unix").map_err(Error::Config),
            None => Ok(()),
        }
    }

    /// unit `unit` が開く socket ([`Server::unix_path`]) が台と CLI で同じ場所を指すか。
    /// 書かれた `unix` も既定の path も同じ規則で見る。既定が相対パスになる (`$HOME`
    /// が相対パス) なら、絶対パスを `[server] unix` に書く案内を添える。
    pub fn check_unix_for(&self, unit: &str) -> Result<()> {
        if self.unix.is_some() {
            return self.check_unix();
        }
        let path = self.unix_path(unit);
        check_socket_path(&path, &format!("the default operations socket of `{unit}`"))
            .map_err(|e| Error::Config(format!("{e}; write an absolute path as [server] unix")))
    }
}

/// socket の path が台と CLI で同じ場所を指すか。相対パスは台と CLI で cwd が違うので
/// 同じ場所を指さない。
///
/// 長さは見ない。台も CLI も sockat で bind / connect するので、`sun_path` に収まらない
/// path にも届く (`gateway_core::unix_socket`)。
fn check_socket_path(path: &Path, what: &str) -> std::result::Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "{what} must be an absolute path, not `{}`; the unit and the CLI run in different directories",
            path.display()
        ));
    }
    Ok(())
}

/// 既定の待ち受け先。
///
/// 11300 は小文字の `llm` の字形から 113、gateway らしく末尾を 00 にしたもの。
fn default_listen() -> String {
    "127.0.0.1:11300".to_owned()
}

/// 起きたことを送る先 (DR-0012)。
///
/// 見る側が繋ぎに来る形 (SSE) だと、待ち受けを複数並べたときに**掴んだ 1 つの
/// 面の分しか見えない**。こちらから送れば、面がいくつあっても同じ受け口に
/// 集まる。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    /// 受け口の根。ここに受け取る側が決めたパスを足した先へ送る。
    ///
    /// **どちらも書かなければ送らない** (機能ごと無効)。複数の受け口へ
    /// 届けるなら [`Self::base_urls`] に並べる。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,

    /// 受け口の根を複数。[`Self::base_url`] と併記すると両方へ届く。
    ///
    /// 同じ知らせを全部の受け口へ流す。どの受け口宛かを gateway は選ばない —
    /// 会話の id は世界で一意で、受け取った側が自分の知らない会話を捨てる
    /// (DR-0012)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_urls: Vec<String>,

    /// 合言葉を置いたファイル。
    ///
    /// 設定に直接書かせないのは、設定ファイルが人の目に触れる場所 (共有した
    /// 土台・差分・貼り付けたログ) を通りやすいため。
    #[serde(default = "default_token_file", with = "path_expand::serde_path")]
    pub token_file: PathBuf,
}

impl Default for Webhook {
    fn default() -> Self {
        Self {
            base_url: None,
            base_urls: Vec::new(),
            token_file: default_token_file(),
        }
    }
}

impl Webhook {
    /// 書いてある受け口を、書いた順に重複なく。
    ///
    /// 同じ根を 2 度書いても送る先は 1 つ。読めない根はそれだけを外し、
    /// 残りへは送り続ける (1 つの書き間違いで全部止めない)。
    pub fn destinations(&self) -> (Vec<url::Url>, Vec<String>) {
        let mut urls: Vec<url::Url> = Vec::new();
        let mut refused = Vec::new();
        for base in self.base_url.iter().chain(&self.base_urls) {
            match destination_url(base) {
                Ok(url) if urls.contains(&url) => {}
                Ok(url) => urls.push(url),
                Err(reason) => refused.push(reason),
            }
        }
        (urls, refused)
    }
}

/// 設定された根に、受け取る側が決めたパスを足す。
fn destination_url(base: &str) -> std::result::Result<url::Url, String> {
    let mut url = url::Url::parse(base).map_err(|e| format!("`{base}` is not a URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("`{base}` must be http or https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("`{base}` must not contain userinfo"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(format!("`{base}` must not contain a query or fragment"));
    }
    url.path_segments_mut()
        .map_err(|_| format!("`{base}` cannot be used as a base URL"))?
        .pop_if_empty()
        .push("webhook")
        .push("llm-gateway");
    Ok(url)
}

/// 運用系の口の呼び手 1 つ (`[callers.<name>]`、DR-0043 決定 1)。
///
/// 呼び手は自分の鍵で request ごとに token を署名し、gateway は `jwks_url` の鍵で
/// 確かめる。`jwks_url` へ取りに行くのは走っている unit で、設定の読み込みと
/// `check` はネットワークに出ない。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    /// 呼び手の公開鍵の置き場 (JWKS)。https だけで、userinfo と fragment を持たない。
    #[serde(deserialize_with = "url_without_echo")]
    pub jwks_url: url::Url,

    /// token の `iss` と完全一致で比べる名前。省略時は表の名前 ([`Caller::iss`])。
    /// `[callers]` の中で重複しない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
}

impl Caller {
    /// 実効の `iss`。書いていなければ表の名前 (`name`)。
    pub fn iss<'a>(&'a self, name: &'a str) -> &'a str {
        self.iss.as_deref().unwrap_or(name)
    }
}

/// 既定の合言葉の置き場。受け取る側 (ccmsg) が置く場所に合わせる。
fn default_token_file() -> PathBuf {
    xdg_dir("XDG_DATA_HOME", ".local/share")
        .join("ccmsg")
        .join("webhook-llm-gateway.token")
}

/// 認証情報の置き場。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Store {
    /// 1 認証情報 1 ファイル。平文。
    File {
        /// 省略時は `$XDG_STATE_HOME/llm-gateway/credentials`。
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "path_expand::serde_opt_path"
        )]
        dir: Option<PathBuf>,
    },
}

impl Default for Store {
    fn default() -> Self {
        Self::File { dir: None }
    }
}

impl Store {
    /// 実際に使う置き場。
    pub fn resolve_dir(&self) -> PathBuf {
        match self {
            Self::File { dir: Some(d) } => d.clone(),
            Self::File { dir: None } => default_credentials_dir(),
        }
    }
}

/// 日 / 月の枠の数の置き場。書き手 (待ち受け先) ごとのファイルに書き、読むときに
/// 合わせる。消えると数え直しになり、その日 / 月の枠を超えて通しうるので state に置く。
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitStore {
    /// 省略時は `$XDG_STATE_HOME/llm-gateway/ratelimit`。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "path_expand::serde_opt_path"
    )]
    pub dir: Option<PathBuf>,
}

impl RateLimitStore {
    /// 実際に使う置き場。
    pub fn resolve_dir(&self) -> PathBuf {
        self.dir
            .clone()
            .unwrap_or_else(|| default_state_dir().join("ratelimit"))
    }
}

/// 名前をそのまま置き場のファイル名・ディレクトリ名にしてよいか。
///
/// 英数字と `.` `_` `-` だけを許し、空と `.` で始まるもの (隠しファイル、`..`) は
/// 断る。固定の秘密の id、自動の鍵の ns (DR-0037 §12)、一時ダンプの ns
/// (DR-0038 決定 6) が同じ規則で確かめる。
pub fn is_file_name_safe(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 固定の秘密の id を検査する。id は置き場のファイル名 (`<id>.json`) になるので、
/// [`is_file_name_safe`] の規則で確かめる。
fn check_secret_id(id: &str) -> Result<()> {
    if is_file_name_safe(id) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "secret id `{id}` may contain only letters, digits, `.`, `_` and `-`, and must not start with `.`"
        )))
    }
}

/// 固定の秘密 1 つの宣言。
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretSpec {
    /// この秘密で上流へ出してよい数。どれか 1 つでも埋まったら 429。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<gateway_core::ratelimit::Limit>,
}

/// `[secrets]` を読む。置き場の設定 (`type` / `dir`) を書いていた形は、移った先を
/// 言って断る (id として読むと、何が違うのか分からない型の誤りになる)。
fn secret_specs<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, SecretSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let table = toml::Table::deserialize(deserializer)?;
    let mut specs = BTreeMap::new();
    for (id, value) in table {
        if !value.is_table() && matches!(id.as_str(), "type" | "dir") {
            return Err(D::Error::custom(
                "`[secrets] type` / `dir` moved to `[secret_store]` (write `[secret_store]` with `type = \"file\"`)",
            ));
        }
        let spec: SecretSpec = value
            .try_into()
            .map_err(|e| D::Error::custom(format!("secrets.{id}: {e}")))?;
        specs.insert(id, spec);
    }
    Ok(specs)
}

/// URL で `/ns-<ns>/` の直後の段に gateway が使っている名前。行き先の名前に
/// できない (`llm` は LLM 経路の移行先として押さえておく、DR-0030 §2)。
pub const RESERVED_UPSTREAM_NAMES: [&str; 3] = ["v1", "llm-gateway", "llm"];

/// 固定の秘密の置き場 (DR-0030 §5)。認証情報とはディレクトリを分ける。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SecretStore {
    /// 1 秘密 1 ファイル (`<id>.json`)。平文。
    File {
        /// 省略時は `$XDG_STATE_HOME/llm-gateway/secrets`。
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "path_expand::serde_opt_path"
        )]
        dir: Option<PathBuf>,
    },
}

impl Default for SecretStore {
    fn default() -> Self {
        Self::File { dir: None }
    }
}

impl SecretStore {
    /// 実際に使う置き場。
    pub fn resolve_dir(&self) -> PathBuf {
        match self {
            Self::File { dir: Some(d) } => d.clone(),
            Self::File { dir: None } => default_state_dir().join("secrets"),
        }
    }
}

/// 読み直しでは変えられない欄の、1 つの変化 (DR-0032 決定 4)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedChange {
    /// 欄の名前 (`[server] listen` のように設定に書く形)。
    pub field: &'static str,
    /// 旧と新の値。秘密を含みうる欄は `None` (欄名だけを出す)。
    pub values: Option<(String, String)>,
}

impl FixedChange {
    fn shown<T: Serialize + PartialEq + ?Sized>(
        into: &mut Vec<Self>,
        field: &'static str,
        before: &T,
        after: &T,
    ) {
        if before != after {
            into.push(Self {
                field,
                values: Some((shown_value(before), shown_value(after))),
            });
        }
    }

    fn hidden(into: &mut Vec<Self>, field: &'static str, same: bool) {
        if !same {
            into.push(Self {
                field,
                values: None,
            });
        }
    }
}

impl std::fmt::Display for FixedChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.values {
            Some((before, after)) => write!(f, "{} changed ({before} -> {after})", self.field),
            None => write!(f, "{} changed", self.field),
        }
    }
}

/// 欄の値を 1 行で見せる形。文字列はそのまま、書かれていなければ `unset`、
/// 表は JSON の 1 行にする。
fn shown_value<T: Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(serde_json::Value::Null) => "unset".to_owned(),
        Ok(other) => other.to_string(),
        Err(e) => format!("<{e}>"),
    }
}

/// 使用量の日次集計の置き場 (DR-0011)。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Stats {
    /// 省略時は `$XDG_STATE_HOME/llm-gateway/stats`。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "path_expand::serde_opt_path"
    )]
    pub dir: Option<PathBuf>,
    /// cache に乗らなかった request を、研究用に何本まで取っておくか
    /// (`keepalive/uncached/`、DR-0027 決定 9)。
    #[serde(default = "default_uncached_keep")]
    pub uncached_keep: usize,
    /// 同じく、何日まで取っておくか。
    #[serde(default = "default_uncached_days")]
    pub uncached_days: u32,
    /// 枠照会 API を定期的に聞く周期 (DR-0044 決定 9)。`0` で聞かない。
    ///
    /// 聞くのは前の周期で聞けてから流した credential だけ。モデル別の枠は
    /// 応答ヘッダに出ないので、これが推移 (`usage-history/`) の行の密度を決める。
    #[serde(default = "default_quota_poll_interval", with = "human_duration")]
    pub quota_poll_interval: Duration,
}

/// 枠照会 API を定期的に聞く周期の既定 (kawaz 裁定 2026-11-21)。
///
/// 貯まった推移から後で見直す前提の値。
fn default_quota_poll_interval() -> Duration {
    Duration::from_secs(5 * 60)
}

/// 枠照会 API を定期的に聞く周期の下限 (`0` で止める時を除く)。
///
/// 照会の口は公開ドキュメントに無い。行の密度のために 1 分より細かく聞く
/// 意味は無く (利用率は 1 % 刻み)、聞きすぎで断られる危険だけが増える。
pub const MIN_QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// 取っておく本数の既定。
///
/// 会話 1 本ぶんの本文が数百 KB なので、50 本でも置き場は数十 MB に収まる。
const fn default_uncached_keep() -> usize {
    50
}

/// 取っておく日数の既定。1 週間あれば「先週おかしかった」に間に合う。
const fn default_uncached_days() -> u32 {
    7
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            dir: None,
            uncached_keep: default_uncached_keep(),
            uncached_days: default_uncached_days(),
            quota_poll_interval: default_quota_poll_interval(),
        }
    }
}

impl Stats {
    /// 実際に使う置き場。
    pub fn resolve_dir(&self) -> PathBuf {
        self.dir.clone().unwrap_or_else(default_stats_dir)
    }

    /// 乗らなかった request をどこまで取っておくか。
    pub fn uncached_limits(&self) -> crate::cache::keepalive::uncached::Limits {
        crate::cache::keepalive::uncached::Limits {
            keep: self.uncached_keep,
            days: self.uncached_days,
        }
    }
}

/// 認証情報 1 件の宣言。
///
/// 秘密そのものは store 側の `<key>.json` が持つ。ここで決めるのは payload の形と
/// login / refresh の手順だけで、接続先や話す API は [`RouteSpec`] が持つ。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CredentialSpec {
    /// Anthropic のサブスク OAuth。
    ClaudeOauth,
    /// ChatGPT のサブスク OAuth。
    CodexOauth,
    /// Bedrock の API key。
    BedrockApiKey,
}

impl CredentialSpec {
    /// config.toml と保存 payload に共通する種別名。
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::ClaudeOauth => "claude_oauth",
            Self::CodexOauth => "codex_oauth",
            Self::BedrockApiKey => "bedrock_api_key",
        }
    }

    /// gateway の HTTP ページだけで再認可を完結できる種別か。
    pub fn supports_web_login(&self) -> bool {
        matches!(self, Self::ClaudeOauth)
    }
}

/// 一時ダンプの歯止めと既定値 (DR-0038 決定 3)。
///
/// どのキーも既定値を持つので、テーブルごと書かなくてよい。on / off や対象の
/// ns は持たない (書いたものは消し忘れでそのまま常設になる)。`daemon reload` で
/// 差し替わると以後の `start` に効き、動いている系列は始めた時の値のまま。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DumpConfig {
    /// `--timeout` を書かなかった時の長さ。
    #[serde(default = "default_dump_default_timeout", with = "human_duration")]
    pub default_timeout: Duration,
    /// `--max-bytes` を書かなかった時の、系列 1 つの上限 (bytes)。
    #[serde(default = "default_dump_default_max_bytes")]
    pub default_max_bytes: u64,
    /// `--timeout` に許す上限。`cleanup_ttl` 以下。
    #[serde(default = "default_dump_max_timeout", with = "human_duration")]
    pub max_timeout: Duration,
    /// 動いている系列の実使用量の合計の上限 (bytes)。
    #[serde(default = "default_dump_max_total_bytes")]
    pub max_total_bytes: u64,
    /// 置き場のファイルシステムに必ず残す空き容量 (bytes)。
    #[serde(default = "default_dump_fs_min_free")]
    pub fs_min_free: u64,
    /// 系列を始めてから、ディレクトリごと消すまでの長さ。
    #[serde(default = "default_dump_cleanup_ttl", with = "human_duration")]
    pub cleanup_ttl: Duration,
    /// 同時に動かせる系列の数。
    #[serde(default = "default_dump_max_concurrency")]
    pub max_concurrency: usize,
}

impl Default for DumpConfig {
    fn default() -> Self {
        Self {
            default_timeout: default_dump_default_timeout(),
            default_max_bytes: default_dump_default_max_bytes(),
            max_timeout: default_dump_max_timeout(),
            max_total_bytes: default_dump_max_total_bytes(),
            fs_min_free: default_dump_fs_min_free(),
            cleanup_ttl: default_dump_cleanup_ttl(),
            max_concurrency: default_dump_max_concurrency(),
        }
    }
}

fn default_dump_default_timeout() -> Duration {
    Duration::from_secs(5 * 60)
}

/// Claude Code の 1 本は request で 500 KB 前後〜1 MB 弱あり、並列の worker が
/// 重なるので、reference の例 (5 MiB) より大きく取る。
fn default_dump_default_max_bytes() -> u64 {
    200 * 1024 * 1024
}

fn default_dump_max_timeout() -> Duration {
    Duration::from_secs(24 * 3600)
}

fn default_dump_max_total_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}

fn default_dump_fs_min_free() -> u64 {
    1024 * 1024 * 1024
}

fn default_dump_cleanup_ttl() -> Duration {
    Duration::from_secs(48 * 3600)
}

fn default_dump_max_concurrency() -> usize {
    16
}

/// upstream service status の設定。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StatusConfig {
    #[serde(default = "default_status_refresh_interval", with = "human_duration")]
    pub refresh_interval: Duration,
    #[serde(default = "default_status_stale_after", with = "human_duration")]
    pub stale_after: Duration,
    #[serde(default = "default_status_observation_ttl", with = "human_duration")]
    pub observation_ttl: Duration,
    #[serde(
        default = "default_status_failure_refresh_cooldown",
        with = "human_duration"
    )]
    pub failure_refresh_cooldown: Duration,
    #[serde(default = "default_status_request_timeout", with = "human_duration")]
    pub request_timeout: Duration,
    #[serde(default)]
    pub sources: BTreeMap<String, StatusSourceSpec>,
}
impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            refresh_interval: default_status_refresh_interval(),
            stale_after: default_status_stale_after(),
            observation_ttl: default_status_observation_ttl(),
            failure_refresh_cooldown: default_status_failure_refresh_cooldown(),
            request_timeout: default_status_request_timeout(),
            sources: BTreeMap::new(),
        }
    }
}
fn default_status_refresh_interval() -> Duration {
    Duration::from_secs(60)
}
fn default_status_stale_after() -> Duration {
    Duration::from_secs(300)
}
fn default_status_observation_ttl() -> Duration {
    Duration::from_secs(300)
}
fn default_status_failure_refresh_cooldown() -> Duration {
    Duration::from_secs(30)
}
fn default_status_request_timeout() -> Duration {
    Duration::from_secs(5)
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StatusSourceSpec {
    StatuspageV2 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        summary_url: url::Url,
        incidents_url: url::Url,
        page_url: url::Url,
        #[serde(default)]
        components: Vec<String>,
    },
    Link {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        page_url: url::Url,
    },
}
impl StatusSourceSpec {
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::StatuspageV2 { name, .. } | Self::Link { name, .. } => name.as_deref(),
        }
    }
    pub fn page_url(&self) -> &url::Url {
        match self {
            Self::StatuspageV2 { page_url, .. } | Self::Link { page_url, .. } => page_url,
        }
    }
    fn urls(&self) -> Vec<&url::Url> {
        match self {
            Self::StatuspageV2 {
                summary_url,
                incidents_url,
                page_url,
                ..
            } => vec![summary_url, incidents_url, page_url],
            Self::Link { page_url, .. } => vec![page_url],
        }
    }
}

/// URL を読む。読めない時の文に URL を出さない (userinfo に秘密を含みうる)。
///
/// Design rationale: `url::Url` の `Deserialize` は失敗の文に入力の URL をそのまま
/// 載せ、`check` の出力や起動時のログに残る。文字列で受けて自分で読む。
fn url_without_echo<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<url::Url, D::Error> {
    let text = String::deserialize(deserializer)?;
    url::Url::parse(&text).map_err(|e| {
        serde::de::Error::custom(format!(
            "is not a valid URL ({e}); the value is not shown because it may hold credentials"
        ))
    })
}

mod human_duration {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &Duration,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&duration::format(*value).to_string())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Duration, D::Error> {
        let text = String::deserialize(deserializer)?;
        duration::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// upstream へ出る 1 経路。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSpec {
    /// 話す API。Auth は `credential` が指す認証情報の形から独立して選ぶ。
    pub provider: Provider,
    /// store から使う認証情報。転送先が認証を持つ経路では省略する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// 接続先。省略時は provider の既定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 公式状態を取得する status source。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_source: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// upstream が受け付けない beta フラグ。Anthropic 方言だけが使う。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_beta: Option<Vec<String>>,
    /// discovery できない経路で公開するモデル。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// この経路で扱わないモデル。namespace の exclude に足して効く。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// upstream の API 方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    Openai,
}

impl RouteSpec {
    pub fn url(&self) -> &str {
        self.url.as_deref().unwrap_or(match self.provider {
            Provider::Anthropic => "https://api.anthropic.com",
            Provider::Openai => "https://chatgpt.com/backend-api/codex",
        })
    }

    pub fn credential<'a>(&self, config: &'a Config) -> Option<&'a CredentialSpec> {
        self.credential
            .as_deref()
            .and_then(|name| config.credentials.get(name))
    }

    pub fn needs_secret(&self) -> bool {
        self.credential.is_some()
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn exclude(&self) -> &[String] {
        &self.exclude
    }

    pub fn declared_models(&self) -> &[String] {
        &self.models
    }

    pub fn discovery_flavor(&self, config: &Config) -> Option<crate::discovery::Flavor> {
        match (self.provider, self.credential(config)) {
            (Provider::Anthropic, Some(CredentialSpec::ClaudeOauth)) => {
                Some(crate::discovery::Flavor::Anthropic)
            }
            (Provider::Anthropic, Some(CredentialSpec::BedrockApiKey)) => {
                Some(crate::discovery::Flavor::Bedrock)
            }
            (Provider::Openai, Some(CredentialSpec::CodexOauth)) => {
                Some(crate::discovery::Flavor::OpenAiCodex)
            }
            (Provider::Anthropic, None)
            | (Provider::Anthropic, Some(CredentialSpec::CodexOauth))
            | (Provider::Openai, _) => None,
        }
    }
}

fn validate_route(name: &str, route: &RouteSpec, config: &Config) -> Result<()> {
    let credential = route.credential(config);
    let supported = matches!(
        (route.provider, credential),
        (Provider::Anthropic, Some(CredentialSpec::ClaudeOauth))
            | (Provider::Anthropic, Some(CredentialSpec::BedrockApiKey))
            | (Provider::Anthropic, None)
            | (Provider::Openai, Some(CredentialSpec::CodexOauth))
    );
    if supported {
        return Ok(());
    }
    let credential_type = credential.map_or("none", CredentialSpec::type_name);
    Err(Error::Config(format!(
        "route `{name}` cannot combine provider `{:?}` with credential type `{credential_type}`",
        route.provider
    )))
}

impl Config {
    /// このモデル (解決後の名前) の thinking が account に束縛されるか (DR-0035 §1)。
    pub fn thinking_is_account_bound(&self, model: &str) -> bool {
        crate::pattern::matches_any(&self.account_bound_thinking, model)
    }

    /// 読み込む。設定に矛盾があればここで弾く。
    pub fn load(path: &Path) -> Result<Self> {
        // 土台 (`extends`) があれば先に畳む (DR-0013)。
        let merged = extends::resolve(path)?;
        let config: Self = merged.try_into().map_err(|e| {
            Error::Config(format!(
                "{} is invalid: {e} (seen after merging with its base)",
                path.display()
            ))
        })?;
        config.validate()?;
        let mut config = config;
        config.bind_auto_key_rings();
        Ok(config)
    }

    /// この namespace の自動の鍵のファイル (DR-0037 §12)。
    ///
    /// daemon の入れ替え・検証・`auth token` の 3 者がここから同じ置き場を引く。
    /// 兄弟の unit と共有する走行状態なので `[stats] dir` の下に置く。
    pub fn auto_keys_path(&self, ns: &str) -> PathBuf {
        self.stats
            .resolve_dir()
            .join("jwt-keys")
            .join(format!("{ns}.jwks.jsonl"))
    }

    /// `jwt` の namespace に、自動の鍵束を検証元として結びつける (DR-0037 §16)。
    ///
    /// 置き場は `[stats] dir` (最上位) と ns の名前で決まり、ns の欄を読む時点では
    /// 分からないので、設定を読み終えてから結ぶ。ファイルが無くてもよい。
    pub fn bind_auto_key_rings(&mut self) {
        let paths: Vec<(String, PathBuf)> = self
            .namespaces
            .keys()
            .map(|name| (name.clone(), self.auto_keys_path(name)))
            .collect();
        for (name, path) in paths {
            if let Some(Namespace {
                auth: NsAuth::Jwt(jwt),
                ..
            }) = self.namespaces.get_mut(&name)
            {
                jwt.auto_ring = Some(gateway_core::ns::jwt::KeyRing::from_optional_file(path));
            }
        }
    }

    /// 参照先が揃っているかを確かめる。
    ///
    /// 起動時に落としておかないと、その規則を最初に踏んだ人が
    /// 500 を見るまで誰も気づかない。
    pub fn validate(&self) -> Result<()> {
        // 片付けは始めた時刻から `cleanup_ttl` で消すので、それより長い時限を
        // 許すと動いている系列が消される (DR-0038 決定 3)。
        if self.dump.max_timeout > self.dump.cleanup_ttl {
            return Err(Error::Config(format!(
                "[dump] max_timeout ({}) must not exceed cleanup_ttl ({}); a dump would be removed while it is still running",
                duration::format(self.dump.max_timeout),
                duration::format(self.dump.cleanup_ttl)
            )));
        }
        if self.dump.max_concurrency == 0 || self.dump.default_max_bytes == 0 {
            return Err(Error::Config(
                "[dump] max_concurrency and default_max_bytes must be larger than zero".to_owned(),
            ));
        }
        if self.dump.default_timeout.is_zero() || self.dump.default_timeout > self.dump.max_timeout
        {
            return Err(Error::Config(format!(
                "[dump] default_timeout ({}) must be longer than zero and at most max_timeout ({})",
                duration::format(self.dump.default_timeout),
                duration::format(self.dump.max_timeout)
            )));
        }
        let poll = self.stats.quota_poll_interval;
        if !poll.is_zero() && poll < MIN_QUOTA_POLL_INTERVAL {
            return Err(Error::Config(format!(
                "[stats] quota_poll_interval ({}) must be 0 (off) or at least {}; the quota API is not meant to be polled that often",
                duration::format(poll),
                duration::format(MIN_QUOTA_POLL_INTERVAL)
            )));
        }
        if self.account_bound_thinking.iter().any(String::is_empty) {
            return Err(Error::Config(
                "account_bound_thinking has an empty pattern; remove it or write a model name"
                    .to_owned(),
            ));
        }
        let (_, refused) = self.webhook.destinations();
        if let Some(reason) = refused.first() {
            return Err(Error::Config(format!("webhook destination {reason}")));
        }
        self.server.check_unix()?;
        self.validate_callers()?;
        for (name, source) in &self.status.sources {
            if name.is_empty() {
                return Err(Error::Config("status source name is empty".to_owned()));
            }
            for url in source.urls() {
                if url.scheme() != "https" {
                    return Err(Error::Config(format!(
                        "status source `{name}` URL must use HTTPS: {url}"
                    )));
                }
            }
        }
        for (name, route) in &self.routes {
            if name.is_empty() {
                return Err(Error::Config("route name is empty".to_owned()));
            }
            if let Some(credential) = &route.credential
                && !self.credentials.contains_key(credential)
            {
                return Err(Error::Config(format!(
                    "route `{name}` references credential `{credential}`, which is not defined"
                )));
            }
            if let Some(source) = &route.status_source
                && !self.status.sources.contains_key(source)
            {
                return Err(Error::Config(format!(
                    "route `{name}` references status source `{source}`, which is not defined"
                )));
            }
            validate_route(name, route, self)?;
        }
        for id in self
            .secrets
            .keys()
            .chain(self.upstreams.values().map(|u| &u.secret))
        {
            check_secret_id(id)?;
        }
        for (name, upstream) in &self.upstreams {
            gateway_core::upstream::check_name(name, &RESERVED_UPSTREAM_NAMES)
                .map_err(Error::Config)?;
            upstream.check_url().map_err(Error::Config)?;
        }
        for (name, ns) in &self.namespaces {
            if name.is_empty() {
                return Err(Error::Config("namespace name is empty".to_owned()));
            }
            self.validate_namespace(name, ns)?;
        }
        Ok(())
    }

    /// `[callers]` を確かめる (DR-0043 決定 6)。`jwks_url` へは取りに行かない。
    ///
    /// `iss` と `jwks_url` はどちらも呼び手ごとに 1 つ。同じ鍵束を 2 つの呼び手が指すと、
    /// 片方の鍵でもう片方の `iss` を名乗った token が通り、鍵空間の分離が崩れる。
    fn validate_callers(&self) -> Result<()> {
        let mut issuers: BTreeMap<&str, &str> = BTreeMap::new();
        let mut key_sets: BTreeMap<&url::Url, &str> = BTreeMap::new();
        for (name, caller) in &self.callers {
            if !is_file_name_safe(name) {
                return Err(Error::Config(format!(
                    "caller name `{name}` may contain only letters, digits, `.`, `_` and `-`, and must not start with `.`"
                )));
            }
            // URL は userinfo に秘密を含みうるので、断る文に URL を出さない。
            let url = &caller.jwks_url;
            if url.scheme() != "https" {
                return Err(Error::Config(format!(
                    "[callers.{name}] jwks_url must use https, not `{}`",
                    url.scheme()
                )));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(Error::Config(format!(
                    "[callers.{name}] jwks_url must not contain userinfo"
                )));
            }
            if url.fragment().is_some() {
                return Err(Error::Config(format!(
                    "[callers.{name}] jwks_url must not contain a fragment"
                )));
            }
            let iss = caller.iss(name);
            if iss.is_empty() {
                return Err(Error::Config(format!(
                    "[callers.{name}] iss is empty; write the caller's iss, or remove it to use `{name}`"
                )));
            }
            if let Some(other) = issuers.insert(iss, name) {
                return Err(Error::Config(format!(
                    "[callers.{other}] and [callers.{name}] both use iss `{iss}`; give each caller its own iss"
                )));
            }
            // URL は比べた形 (url の正規化の後) で同じかを見る。断る文に URL は出さない。
            if let Some(other) = key_sets.insert(url, name) {
                return Err(Error::Config(format!(
                    "[callers.{other}] and [callers.{name}] have the same jwks_url; give each caller its own key set"
                )));
            }
        }
        Ok(())
    }

    fn validate_namespace(&self, ns_name: &str, ns: &Namespace) -> Result<()> {
        // 自動の鍵のファイル名になる (DR-0037 §12)。
        if matches!(ns.auth, NsAuth::Jwt(_)) && !is_file_name_safe(ns_name) {
            return Err(Error::Config(format!(
                "namespace `{ns_name}` uses auth = \"jwt\", so its name may contain only letters, digits, `.`, `_` and `-`, and must not start with `.` (it names the file of its automatic keys)"
            )));
        }
        for upstream in ns.allow.keys() {
            if !self.upstreams.contains_key(upstream) {
                tracing::warn!(
                    namespace = ns_name,
                    upstream = upstream.as_str(),
                    "the namespace allow list names an upstream that is not configured; it lets nothing through"
                );
            }
        }
        let known = |name: &String| self.routes.contains_key(name);

        for name in &ns.routes {
            if !known(name) {
                return Err(Error::Config(format!(
                    "namespace `{ns_name}` references route `{name}`, which is not defined"
                )));
            }
        }
        for (i, rule) in ns.cache.iter().enumerate() {
            if rule.models.is_empty() {
                return Err(Error::Config(format!(
                    "namespace `{ns_name}` cache[{i}] does not specify models"
                )));
            }
        }
        for (i, rule) in ns.routing.iter().enumerate() {
            if rule.models.is_empty() {
                return Err(Error::Config(format!(
                    "namespace `{ns_name}` routing[{i}] does not specify models"
                )));
            }
            if rule.routes.is_empty() {
                return Err(Error::Config(format!(
                    "namespace `{ns_name}` routing[{i}] ({}) does not specify routes",
                    rule.models.join(", ")
                )));
            }
            if rule
                .routes
                .iter()
                .any(|group| matches!(group, RouteGroup::Equal(routes) if routes.is_empty()))
            {
                return Err(Error::Config(format!(
                    "namespace `{ns_name}` routing[{i}] ({}) contains an empty route group",
                    rule.models.join(", ")
                )));
            }
            for name in rule.routes.iter().flat_map(RouteGroup::routes) {
                if !self.routes.contains_key(name) {
                    return Err(Error::Config(format!(
                        "namespace `{ns_name}` routing[{i}] ({}) references route `{name}`, which is not defined",
                        rule.models.join(", ")
                    )));
                }
            }
            // 上限は同格グループの中にも書けるので、全要素を見る。
            for entry in rule.routes.iter().flat_map(RouteGroup::entries) {
                let Some(step) = entry.pace_cap().and_then(|cap| cap.step) else {
                    continue;
                };
                // 窓長は実行時にしか分からないので、割合指定は 0 でないこと
                // しか見られない。絶対指定は書かれた値をそのまま見る。
                let never_grows = match step {
                    WindowSpan::Absolute(seconds) => seconds == 0,
                    WindowSpan::Ratio(share) => share.as_fraction() == 0.0,
                };
                if never_grows {
                    return Err(Error::Config(format!(
                        "namespace `{ns_name}` routing[{i}] route `{}` has a pace_cap step of zero; the budget would never grow",
                        entry.name()
                    )));
                }
            }
        }
        Ok(())
    }

    /// 読み直しでは変えられない欄のうち、`other` で値が変わったもの (DR-0032 決定 4)。
    ///
    /// どれも走っているプロセスが起動時に掴むか写し取るもので、設定を
    /// 差し替えても効かない。変わっていれば読み直し全体を断る — 他の欄だけ
    /// 差し替えると、ファイルの値と走っている値が食い違ったままになる。
    ///
    /// 旧→新の値を添えるのは、どこを戻せば読み直せるかを探さずに済むため。
    /// 秘密を含みうる欄 (送り先の URL、中継の宛先と秘密) は欄名だけにする。
    pub fn fixed_at_start_changes(&self, other: &Config) -> Vec<FixedChange> {
        let mut changed = Vec::new();
        let c = &mut changed;
        // 待ち受けている socket そのもの。
        FixedChange::shown(
            c,
            "[server] listen",
            &self.server.listen,
            &other.server.listen,
        );
        // 監督者が子を起こす時に使う unit の定義。
        FixedChange::shown(
            c,
            "[server] binary_path",
            &self.server.binary_path,
            &other.server.binary_path,
        );
        FixedChange::shown(
            c,
            "[server] disabled",
            &self.server.disabled,
            &other.server.disabled,
        );
        // 運用系の口の socket も起動時に bind する (DR-0043 決定 7)。
        FixedChange::shown(c, "[server] unix", &self.server.unix, &other.server.unix);
        // credential の置き場は起動時に開く。
        FixedChange::shown(c, "[store]", &self.store, &other.store);
        // 集計の置き場と、送り直す役の上限 (keepalive の控え) は起動時に写す。
        FixedChange::shown(c, "[stats]", &self.stats, &other.stats);
        // 一覧を取り直す仕事は起動時の間隔で回り続ける。
        FixedChange::shown(c, "[discovery]", &self.discovery, &other.discovery);
        // 送り先は起動時に立てた仕事が持つ。URL に token を埋める送り先がある。
        FixedChange::hidden(c, "[webhook]", self.webhook == other.webhook);
        // upstream status の取得は起動時の設定と経路の対応で回る。対応を
        // 持たない経路の出入りは status の側に関わらない。
        FixedChange::shown(c, "[status]", &self.status, &other.status);
        FixedChange::shown(
            c,
            "routes.<name>.status_source",
            &self.status_sources(),
            &other.status_sources(),
        );
        // 無変換の中継は行き先・秘密の置き場・枠を起動時に組む。
        FixedChange::hidden(c, "[upstreams]", self.upstreams == other.upstreams);
        FixedChange::shown(c, "[secret_store]", &self.secret_store, &other.secret_store);
        FixedChange::hidden(c, "[secrets]", self.secrets == other.secrets);
        FixedChange::shown(c, "[ratelimit]", &self.ratelimit, &other.ratelimit);
        changed
    }

    /// status_source を書いた経路と、その source。
    fn status_sources(&self) -> BTreeMap<&str, &str> {
        self.routes
            .iter()
            .filter_map(|(name, route)| Some((name.as_str(), route.status_source.as_deref()?)))
            .collect()
    }

    /// 名前で namespace を引く。書いていなければ無い。
    ///
    /// パスに namespace が無いリクエストは `default` を引く。`[ns.default]` を
    /// 書かなければここで None になり、呼び出し側が 404 を返す (DR-0006)。
    pub fn namespace(&self, name: &str) -> Option<&Namespace> {
        self.namespaces.get(name)
    }

    /// 公開している namespace 名。
    pub fn namespace_names(&self) -> Vec<&str> {
        self.namespaces.keys().map(String::as_str).collect()
    }

    /// 経路の規則を 1 つも書いていない namespace。
    ///
    /// 書かなければ `credentials` の宣言順に試すだけなので、設定として矛盾は
    /// していない。ただし namespace を分ける動機はたいてい経路を分けることに
    /// あるので、空なのは書き落とし (節ごと消えた等) である方が多い。拒むと
    /// 正しい設定まで起動できなくなるので、名前を挙げるだけにする。
    pub fn namespaces_without_routing(&self) -> Vec<&str> {
        self.namespaces
            .iter()
            .filter(|(_, ns)| ns.routing.is_empty())
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// 短い名前を 1 つも書いていない namespace。
    ///
    /// 見るのは namespace 自身が書いた分 (`aliases`)。短い名前が無くても
    /// 正式名で呼べば動くので、これも拒まず名前を挙げる。
    pub fn namespaces_without_aliases(&self) -> Vec<&str> {
        self.namespaces
            .iter()
            .filter(|(_, ns)| ns.aliases.is_empty())
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// どの route からも指されていない status source (DR-0021 §4)。
    ///
    /// 指す route が無い source は公式状態を取りに行くだけで、誰の状態も
    /// 説明しない。設定として矛盾はしていない (route 側に `status_source` を
    /// 書き足せば繋がる) ので拒まず、名前を挙げる。
    pub fn status_sources_without_routes(&self) -> Vec<&str> {
        self.status
            .sources
            .keys()
            .filter(|name| {
                !self
                    .routes
                    .values()
                    .any(|route| route.status_source.as_ref() == Some(*name))
            })
            .map(String::as_str)
            .collect()
    }

    /// 比率で書いた `keepalive_horizon` のうち、単価が分からず既定へ落ちるもの。
    ///
    /// 返すのは `(namespace 名, モデル名)`。比率は「そのモデルの分岐時間の
    /// 何割か」を意味するので、単価を持たないモデルでは意味を持てない。
    /// 設定に書いてあるモデル名だけを見る (upstream に聞いて初めて分かる分は、
    /// 起動時にはまだ知らない)。
    /// 経路が扱うと書いてあるモデルのうち、名前が定まっているもの。
    ///
    /// `models` には `gpt-*` のような書き方も混ざる。これはモデル 1 つを
    /// 指す名前ではなく、当たったものを通すという意味なので、単価や catalog と
    /// 突き合わせる相手にはならない。起動していれば upstream に聞いた一覧が
    /// あるが、設定を読むだけの場面ではこれが分かる全部。
    pub fn declared_model_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for route in self.routes.values() {
            for model in route.declared_models() {
                if !model.contains('*') && !names.contains(&model.as_str()) {
                    names.push(model.as_str());
                }
            }
        }
        names
    }

    pub fn keepalive_horizon_without_pricing(
        &self,
        priced: &dyn Fn(&str) -> bool,
    ) -> Vec<(&str, &str)> {
        let declared = self.declared_model_names();

        let mut unpriced = Vec::new();
        for (ns_name, ns) in &self.namespaces {
            for rule in &ns.cache {
                if !matches!(rule.keepalive_horizon, Some(KeepaliveHorizon::Ratio(_))) {
                    continue;
                }
                for model in &declared {
                    if crate::pattern::matches_any(&rule.models, model)
                        && !priced(model)
                        && !unpriced.contains(&(ns_name.as_str(), *model))
                    {
                        unpriced.push((ns_name.as_str(), *model));
                    }
                }
            }
        }
        unpriced
    }

    /// 既定の設定ファイルの場所。
    pub fn default_path() -> PathBuf {
        xdg_dir("XDG_CONFIG_HOME", ".config")
            .join("llm-gateway")
            .join("config.toml")
    }
}

/// パスに namespace が無いときに使う名前。
pub const DEFAULT_NAMESPACE: &str = "default";

impl Namespace {
    /// 実際に使うエイリアス。
    pub fn resolved_aliases(&self) -> BTreeMap<String, String> {
        let mut all = crate::discovery::default_aliases();
        all.extend(self.aliases.clone());
        all
    }

    /// このモデルを扱う経路を、試す順に返す。
    ///
    /// `routing` の上から照合し、最初に当たった規則を使う。当たらなければ
    /// この namespace が使える経路を宣言順に全部試す。
    pub fn routes_for<'a>(&'a self, model: &str, all: &'a Config) -> Vec<&'a str> {
        self.route_groups_for(model, all)
            .into_iter()
            .flatten()
            .collect()
    }

    /// このモデルを扱う経路を、同格グループの境界を保って返す。
    pub(crate) fn route_groups_for<'a>(
        &'a self,
        model: &str,
        all: &'a Config,
    ) -> Vec<Vec<&'a str>> {
        match self.rule_for(model) {
            Some(rule) => rule
                .routes
                .iter()
                .map(|group| group.routes().collect())
                .collect(),
            None => self
                .usable_routes(all)
                .into_iter()
                .map(|route| vec![route])
                .collect(),
        }
    }

    /// このモデルの振り分け規則に書いた経路。規則が当たらなければ空。
    pub(crate) fn routing_entries_for(&self, model: &str) -> Vec<&str> {
        self.rule_for(model)
            .map(|rule| rule.routes.iter().flat_map(RouteGroup::routes).collect())
            .unwrap_or_default()
    }

    /// このモデルに当たる振り分け規則。当たらなければ無い。
    fn rule_for(&self, model: &str) -> Option<&RoutingRule> {
        self.routing
            .iter()
            .find(|rule| crate::pattern::matches_any(&rule.models, model))
    }

    /// このモデルに適用する prompt cache 規則。
    ///
    /// `cache` の上から照合し、最初に当たった規則を使う。
    pub fn cache_for(&self, model: &str) -> Option<&CacheRule> {
        self.cache
            .iter()
            .find(|rule| crate::pattern::matches_any(&rule.models, model))
    }

    /// このモデルで使い切りの繰り上げに入る手前の幅 (DR-0018)。
    ///
    /// 規則に当たらないモデル (= 宣言順に全部試す退化形) では繰り上げない。
    /// 順序を書いていない相手の順序を動かす理由がない。
    pub fn spend_down_for(&self, model: &str) -> Option<WindowSpan> {
        self.rule_for(model)?.spend_down_within
    }

    /// このモデルをこの経路へ流すときの消費上限 (DR-0019)。
    ///
    /// 書いていない経路には上限がない。同じ経路でも、規則ごとに (= モデル群
    /// ごとに、namespace ごとに) 違う上限を書ける。
    pub fn pace_cap_for(&self, model: &str, route: &str) -> Option<PaceCap> {
        self.rule_for(model)?
            .routes
            .iter()
            .flat_map(RouteGroup::entries)
            .find(|entry| entry.name() == route)?
            .pace_cap()
    }

    /// この namespace が使ってよい経路。
    pub fn usable_routes<'a>(&'a self, all: &'a Config) -> Vec<&'a str> {
        if self.routes.is_empty() {
            return all.routes.keys().map(String::as_str).collect();
        }
        self.routes.iter().map(String::as_str).collect()
    }

    /// この経路がこのモデルを扱ってよいか。
    pub fn allows(&self, route: &str, model: &str, all: &Config) -> bool {
        if crate::pattern::matches_any(&self.filter.exclude, model) {
            return false;
        }
        if !self.usable_routes(all).contains(&route) {
            return false;
        }
        match all.routes.get(route) {
            Some(spec) => !crate::pattern::matches_any(spec.exclude(), model),
            None => false,
        }
    }
}

pub use gateway_core::ns::{Authorization, NsAuth, Principal, jwt};

/// 既定の認証情報の置き場。
///
/// cache でなく state に置く。refresh token は消えると再ログインが要るので、
/// 「消えても再生成できる」cache の扱いに合わない。
pub fn default_credentials_dir() -> PathBuf {
    default_state_dir().join("credentials")
}

/// 消えると作り直せないものの置き場。
pub fn default_state_dir() -> PathBuf {
    gateway_core::config::default_state_dir("llm-gateway")
}

/// 既定の日次集計の置き場。
///
/// 認証情報と同じく state に置く。過去日の集計は消えると**作り直せない**
/// (upstream に聞き直す口が無い) ので、cache の扱いに合わない (DR-0011)。
pub fn default_stats_dir() -> PathBuf {
    default_state_dir().join("stats")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 土台を重ねた設定が、そのまま読み込めるところまで通る。
    ///
    /// 待ち受け先だけが違う 2 台を、同じ中身を書き写さずに用意できる
    /// (DR-0013)。畳んだ後の姿で項目名の検査まで通ることを、ここで見る。
    #[test]
    fn a_config_can_stand_on_another_file() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("shared.toml"),
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:8320"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[ns.default]
auth_token = "t"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("unstable.toml"),
            "extends = \"shared.toml\"\n\n[server]\nlisten = \"127.0.0.1:8402\"\n",
        )
        .unwrap();

        let config = Config::load(&dir.path().join("unstable.toml")).unwrap();
        assert_eq!(
            config.server.listen, "127.0.0.1:8402",
            "what it wrote itself"
        );
        assert_eq!(
            config.namespace("default").unwrap().auth,
            NsAuth::token("t"),
            "what comes from the base"
        );
        assert!(config.routes.contains_key("a"));
    }

    /// 実運用を想定した一式。
    const SAMPLE: &str = r#"
[server]
listen = "127.0.0.1:8317"

[store]
type = "file"

[credentials.claude-personal]
type = "claude_oauth"

[credentials.claude-work-a]
type = "claude_oauth"

[credentials.claude-work-b]
type = "claude_oauth"

[credentials.bedrock]
type = "bedrock_api_key"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"

[routes.claude-work-a]
provider = "anthropic"
credential = "claude-work-a"

# fable 専用のアカウント。
[routes.claude-work-b]
provider = "anthropic"
credential = "claude-work-b"
exclude = ["claude-opus-*", "claude-sonnet-*", "claude-haiku-*"]

[routes.bedrock]
provider = "anthropic"
credential = "bedrock"
url = "https://bedrock-mantle.us-east-1.api.aws/anthropic"

[routes.cpa]
provider = "anthropic"
url = "http://127.0.0.1:8320"
models = ["gpt-*"]

# 古い世代は出さない。
[ns.default.filter]
exclude = ["claude-3-*", "claude-opus-4*", "claude-sonnet-4-*"]

# fable は Bedrock 優先 (Claude アカウントを消費しない)。
[[ns.default.routing]]
models = ["claude-fable-*"]
routes = ["bedrock", "claude-work-b", "claude-personal"]

[[ns.default.routing]]
models = ["gpt-*"]
routes = ["cpa"]

[ns.default.aliases]
o = "claude-opus-*"
"#;

    /// 書かない設定の既定は、公式の Preserved thinking の「Accounts and cloud
    /// platforms」の一覧 (Fable 5.2 / Mythos 5.2 / Opus 5.6 / Sonnet 5.6 /
    /// Sonnet 5.5 / Haiku 5.5、2026-12-22 確認) に当たり、それ以外には当たらない。
    ///
    /// 一覧のモデルは別の account へ移ると API が thinking block を黙って捨てるので、
    /// 外れると開始 account への寄せも跨ぎの判定も効かず、推論が音もなく途切れる。
    /// 逆に一覧に無いモデル (同じ系統の旧版を含む) を束縛扱いにすると、別 account へ
    /// 移れる 1 本まで 429 や text 化の対象になるので、隣の版は当たってはならない。
    #[test]
    fn account_bound_thinking_defaults_to_the_published_list() {
        let c = parse("").unwrap();
        for bound in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
        ] {
            assert!(c.thinking_is_account_bound(bound), "{bound}");
            // 日付付きの形も同じモデル。料金表と同じく `<呼び名>-*` で拾う。
            let dated = format!("{bound}-20261001");
            assert!(c.thinking_is_account_bound(&dated), "{dated}");
        }
        for not_bound in [
            // 同じ系統の旧版は一覧に無い。
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            // 呼び名の後ろに桁が続く隣の名前は別のモデル。`claude-haiku-5-5*` と
            // 書いていたら拾ってしまう。
            "claude-haiku-5-50",
            "claude-opus-5-60",
        ] {
            assert!(!c.thinking_is_account_bound(not_bound), "{not_bound}");
        }
        assert_eq!(c.on_thinking_crossing, OnThinkingCrossing::DropThinking);
    }

    #[test]
    fn account_bound_thinking_written_replaces_the_default() {
        let c = parse(r#"account_bound_thinking = ["claude-fable-5-*"]"#).unwrap();
        assert!(c.thinking_is_account_bound("claude-fable-5-1"));
        assert!(!c.thinking_is_account_bound("claude-sonnet-5-5"));
    }

    #[test]
    fn account_bound_thinking_empty_matches_nothing() {
        let c = parse("account_bound_thinking = []").unwrap();
        assert!(!c.thinking_is_account_bound("claude-sonnet-5-5"));
    }

    #[test]
    fn account_bound_thinking_rejects_an_empty_pattern() {
        assert!(parse(r#"account_bound_thinking = [""]"#).is_err());
    }

    #[test]
    fn on_thinking_crossing_reads_all_three_values() {
        for (raw, want) in [
            ("stay", OnThinkingCrossing::Stay),
            ("drop_thinking", OnThinkingCrossing::DropThinking),
            ("thinking_as_text", OnThinkingCrossing::ThinkingAsText),
        ] {
            let c = parse(&format!("on_thinking_crossing = \"{raw}\"")).unwrap();
            assert_eq!(c.on_thinking_crossing, want);
        }
        assert!(parse(r#"on_thinking_crossing = "switch""#).is_err());
    }

    #[test]
    fn a_namespace_reads_its_own_crossing_policy_or_leaves_it_unset() {
        let c = parse("[ns.default]\n[ns.text]\non_thinking_crossing = \"thinking_as_text\"\n")
            .unwrap();
        assert_eq!(c.namespace("default").unwrap().on_thinking_crossing, None);
        assert_eq!(
            c.namespace("text").unwrap().on_thinking_crossing,
            Some(OnThinkingCrossing::ThinkingAsText)
        );
        assert!(parse("[ns.default]\non_thinking_crossing = \"switch\"\n").is_err());
    }

    #[test]
    fn the_account_only_name_of_the_crossing_setting_is_rejected() {
        let err = parse(r#"on_account_switch = "stay""#).unwrap_err();
        assert!(err.to_string().contains("on_account_switch"), "{err}");
        let err = parse("[ns.default]\non_account_switch = \"stay\"\n").unwrap_err();
        assert!(err.to_string().contains("on_account_switch"), "{err}");
    }

    /// `[dump]` は書かなくてよく、書けば既定を置き換える。`max_timeout` は
    /// `cleanup_ttl` を超えられない (DR-0038 決定 3)。
    #[test]
    fn the_dump_table_has_defaults_and_keeps_max_timeout_within_cleanup_ttl() {
        let c = parse("").unwrap();
        assert_eq!(c.dump, DumpConfig::default());
        assert_eq!(c.dump.max_concurrency, 16);
        assert_eq!(c.dump.default_max_bytes, 209_715_200);

        let c = parse("[dump]\ndefault_timeout = \"10m\"\nmax_concurrency = 4\n").unwrap();
        assert_eq!(c.dump.default_timeout, Duration::from_secs(600));
        assert_eq!(c.dump.max_concurrency, 4);

        let err = parse("[dump]\nmax_timeout = \"72h\"\n").unwrap_err();
        assert!(err.to_string().contains("cleanup_ttl"), "{err}");
        let err = parse("[dump]\ndefault_timeout = \"25h\"\n").unwrap_err();
        assert!(err.to_string().contains("default_timeout"), "{err}");
        assert!(parse("[dump]\nmax_concurrency = 0\n").is_err());
        assert!(
            parse("[dump]\nenabled = true\n").is_err(),
            "no on / off in the table"
        );
    }

    /// 枠照会 API を定期的に聞く周期 (`[stats] quota_poll_interval`、DR-0044 決定 9)。
    ///
    /// 書かなければ 5 分 (kawaz 裁定 2026-11-21)。`0` は「聞かない」で、それ以外は
    /// 1 分以上。照会の口は公開ドキュメントに無く、利用率は 1 % 刻みでしか動かない
    /// ので、1 分より細かく聞いても行は増えず、聞きすぎで断られる危険だけが増える。
    /// 境界は 1 分ちょうどを通し、59 秒を断る。
    #[test]
    fn the_quota_poll_interval_is_off_or_at_least_a_minute() {
        let c = parse("").unwrap();
        assert_eq!(c.stats.quota_poll_interval, Duration::from_secs(300));

        let c = parse("[stats]\nquota_poll_interval = \"0\"\n").unwrap();
        assert!(c.stats.quota_poll_interval.is_zero(), "0 turns it off");
        let c = parse("[stats]\nquota_poll_interval = \"1m\"\n").unwrap();
        assert_eq!(c.stats.quota_poll_interval, Duration::from_secs(60));
        let c = parse("[stats]\nquota_poll_interval = \"1h\"\n").unwrap();
        assert_eq!(c.stats.quota_poll_interval, Duration::from_secs(3600));

        let err = parse("[stats]\nquota_poll_interval = \"59s\"\n").unwrap_err();
        assert!(err.to_string().contains("quota_poll_interval"), "{err}");
        assert!(
            parse("[stats]\nquota_poll_interval = 300\n").is_err(),
            "a bare number has no unit"
        );
    }

    fn parse(s: &str) -> Result<Config> {
        let c: Config = toml::from_str(s).map_err(|e| Error::Config(e.to_string()))?;
        c.validate()?;
        Ok(c)
    }

    /// 既定の namespace。`/v1/...` が解決される先。
    pub(super) fn ns(c: &Config) -> &Namespace {
        c.namespace(DEFAULT_NAMESPACE)
            .expect("this config has [ns.default]")
    }

    /// `thinking_display` は API が受け付ける 2 値だけを設定できる。
    ///
    /// 文字列のまま保持せず列挙型に閉じることで、不正値を起動前の設定解析で弾く。
    #[test]
    fn thinking_display_accepts_only_supported_values() {
        for (raw, expected) in [
            ("summarized", ThinkingDisplay::Summarized),
            ("omitted", ThinkingDisplay::Omitted),
        ] {
            let config = parse(&format!("[ns.default]\nthinking_display = \"{raw}\"\n"))
                .unwrap_or_else(|e| panic!("{raw} should be valid: {e}"));
            assert_eq!(ns(&config).thinking_display, Some(expected), "{raw}");
        }

        let error = parse("[ns.default]\nthinking_display = \"visible\"\n")
            .expect_err("an out-of-enum value is a config error");
        let message = error.to_string();
        assert!(message.contains("unknown variant `visible`"), "{message}");
        assert!(
            message.contains("summarized"),
            "lists the accepted values: {message}"
        );
        assert!(
            message.contains("omitted"),
            "lists the accepted values: {message}"
        );
    }

    /// `auth_token` を書かない namespace は、名乗り方に関わらず誰でも通す。
    ///
    /// 境界は手前 (tailnet / リバースプロキシ) で引く前提 (DR-0006)。
    #[test]
    fn namespace_without_token_accepts_everyone() {
        let ns = Namespace::default();
        assert!(ns.auth.is_open(), "the unwritten state");

        for presented in [None, Some("anything"), Some("Bearer anything"), Some("")] {
            assert_eq!(
                ns.auth.verify("n", presented),
                Authorization::Open,
                "{presented:?} passes too"
            );
        }
    }

    /// `auth` を省けば `auth_token` の有無で方式が決まる。`auth = "token"` と明示してもよく、
    /// その時は `auth_token` が要る。方式と欄の食い違いや知らない方式は読み込みで断る。
    #[test]
    fn the_auth_kind_and_its_fields_must_agree() {
        let ns = |body: &str| toml::from_str::<Config>(&format!("[ns.a]\n{body}"));
        assert_eq!(ns("").unwrap().namespaces["a"].auth, NsAuth::Open);
        assert_eq!(
            ns("auth_token = \"t\"").unwrap().namespaces["a"].auth,
            NsAuth::token("t")
        );
        assert_eq!(
            ns("auth = \"token\"\nauth_token = \"t\"")
                .unwrap()
                .namespaces["a"]
                .auth,
            NsAuth::token("t")
        );
        let err = ns("auth = \"token\"").unwrap_err().to_string();
        assert!(err.contains("auth_token"), "{err}");
        assert!(ns("auth = \"basic\"\nauth_token = \"t\"").is_err());

        // 書き戻しは今までどおり `auth_token` だけ。
        let text = toml::to_string(&ns("auth_token = \"t\"").unwrap()).unwrap();
        assert!(
            text.contains("auth_token = \"t\"") && !text.contains("auth = "),
            "{text}"
        );
    }

    /// `jwt` 方式の欄は `auth = "jwt"` とだけ組み合わせられ、鍵と `max_ttl` が要る。
    #[test]
    fn the_jwt_fields_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("keys.jsonl");
        std::fs::write(
            &ring,
            gateway_core::ns::jwt::private_jwk("k1", &gateway_core::ns::jwt::signing_key(&[1; 32]))
                .to_string(),
        )
        .unwrap();
        let ns = |body: &str| toml::from_str::<Config>(&format!("[ns.a]\n{body}"));
        let jwt = |extra: &str| {
            format!(
                "auth = \"jwt\"\nkeys_file = \"{}\"\nmax_ttl = \"400d\"\n{extra}",
                ring.display()
            )
        };
        let ok = ns(&jwt("iss = \"cli\"\n")).unwrap();
        let NsAuth::Jwt(auth) = &ok.namespaces["a"].auth else {
            panic!("jwt expected")
        };
        assert_eq!(auth.ring.kids(), ["k1"]);
        assert_eq!(auth.ring.path(), Some(ring.as_path()));
        assert_eq!(auth.max_ttl_secs, 400 * 86_400);
        assert_eq!(auth.iss.as_deref(), Some("cli"));
        let again = toml::to_string(&ok).unwrap();
        assert!(
            again.contains("keys_file = ") && !again.contains("\"d\""),
            "{again}"
        );
        for (bad, why) in [
            ("auth = \"jwt\"\nmax_ttl = \"1d\"\n".to_owned(), "keys_file"),
            (jwt("auth_token = \"t\"\n"), "auth_token"),
            (jwt("").replace("max_ttl = \"400d\"\n", ""), "max_ttl"),
            (jwt("").replace("400d", "forever"), "duration"),
            ("auth_token = \"t\"\nkeys_file = \"unused\"\n".to_owned(), "belong to"),
            ("auth = \"jwt\"\nmax_ttl = \"1d\"\n[ns.a.keys.k1]\nalg = \"EdDSA\"\npublic = \"AAAA\"\n".to_owned(), "`keys` is replaced by `keys_file`"),
            (jwt("").replace(&ring.display().to_string(), &dir.path().join("none.jsonl").display().to_string()), "check the file"),
        ] {
            let err = ns(&bad).unwrap_err().to_string();
            assert!(err.contains(why), "{why}: {err}");
        }
    }

    /// `keys_file` も他のパスの欄と同じく `~` を開く。開いた先で読みに行くので、
    /// 無いファイルのエラーに開いた後のパスが出る。
    #[test]
    fn keys_file_opens_the_tilde() {
        let home = std::env::var("HOME").expect("tests run with a home");
        let err = toml::from_str::<Config>(
            "[ns.a]\nauth = \"jwt\"\nmax_ttl = \"1d\"\nkeys_file = \"~/llm-gateway-test-no-such-ring.jsonl\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(&format!("{home}/llm-gateway-test-no-such-ring.jsonl")),
            "{err}"
        );
    }

    /// `key_rotation` は `jwt` の欄。既定 7 日、1 時間より短いと断る。既定と違う時だけ
    /// 書き戻す。
    #[test]
    fn key_rotation_is_a_jwt_field_with_a_floor() {
        use gateway_core::ns::jwt;
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("keys.jsonl");
        std::fs::write(
            &ring,
            jwt::private_jwk("k1", &jwt::signing_key(&[1; 32])).to_string(),
        )
        .unwrap();
        let ns = |extra: &str| {
            toml::from_str::<Config>(&format!(
                "[ns.a]\nauth = \"jwt\"\nkeys_file = \"{}\"\nmax_ttl = \"400d\"\n{extra}",
                ring.display()
            ))
        };
        let rotation = |config: &Config| match &config.namespaces["a"].auth {
            NsAuth::Jwt(auth) => auth.key_rotation_secs,
            _ => panic!("jwt expected"),
        };
        let plain = ns("").unwrap();
        assert_eq!(rotation(&plain), jwt::DEFAULT_KEY_ROTATION_SECS);
        assert!(!toml::to_string(&plain).unwrap().contains("key_rotation"));
        let two_days = ns("key_rotation = \"2d\"\n").unwrap();
        assert_eq!(rotation(&two_days), 2 * 86_400);
        assert!(
            toml::to_string(&two_days)
                .unwrap()
                .contains("key_rotation = \"2d\"")
        );
        assert!(ns("key_rotation = \"1h\"\n").is_ok());
        let err = ns("key_rotation = \"59m\"\n").unwrap_err().to_string();
        assert!(err.contains("1h"), "{err}");
        let err = toml::from_str::<Config>("[ns.a]\nkey_rotation = \"1d\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("belong to"), "{err}");
    }

    /// `jwt` の ns の名前は自動の鍵のファイル名になるので、使える文字を限る。
    #[test]
    fn a_jwt_namespace_name_must_be_usable_as_a_file_name() {
        use gateway_core::ns::jwt;
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("keys.jsonl");
        std::fs::write(
            &ring,
            jwt::private_jwk("k1", &jwt::signing_key(&[1; 32])).to_string(),
        )
        .unwrap();
        let config = |name: &str, auth: bool| {
            let body = if auth {
                format!(
                    "auth = \"jwt\"\nkeys_file = \"{}\"\nmax_ttl = \"1d\"\n",
                    ring.display()
                )
            } else {
                String::new()
            };
            toml::from_str::<Config>(&format!("[ns.\"{name}\"]\n{body}")).unwrap()
        };
        assert!(config("lab-1.x_y", true).validate().is_ok());
        for bad in ["a/b", "..", ".hidden", "a b"] {
            let err = config(bad, true).validate().unwrap_err().to_string();
            assert!(err.contains("file"), "{bad}: {err}");
            assert!(config(bad, false).validate().is_ok(), "{bad} without jwt");
        }
    }

    /// 読み込むと、`jwt` の ns に `[stats] dir` の下の自動の鍵束が結びつき、その鍵の
    /// token も通る。
    #[test]
    fn loading_binds_the_automatic_key_ring() {
        use gateway_core::ns::jwt;
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("keys.jsonl");
        std::fs::write(
            &ring,
            jwt::private_jwk("k1", &jwt::signing_key(&[1; 32])).to_string(),
        )
        .unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[stats]\ndir = \"{}\"\n[ns.lab]\nauth = \"jwt\"\nkeys_file = \"{}\"\nmax_ttl = \"1d\"\n",
                dir.path().join("stats").display(),
                ring.display()
            ),
        )
        .unwrap();
        let automatic = dir.path().join("stats/jwt-keys/lab.jwks.jsonl");
        std::fs::create_dir_all(automatic.parent().unwrap()).unwrap();
        std::fs::write(
            &automatic,
            jwt::private_jwk("lab-auto", &jwt::signing_key(&[2; 32])).to_string(),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.auto_keys_path("lab"), automatic);
        let now = crate::credential::time::now_unix();
        let token = jwt::sign(
            &jwt::signing_key(&[2; 32]),
            "lab-auto",
            &serde_json::json!({"sub": "s", "exp": now + 60}),
        );
        assert!(matches!(
            config.namespaces["lab"].auth.verify("lab", Some(&token)),
            Authorization::Accepted(_)
        ));
        // 読み込みを通らない設定 (試験の toml 直読み) には結びつかない。
        let raw: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!matches!(
            raw.namespaces["lab"].auth.verify("lab", Some(&token)),
            Authorization::Accepted(_)
        ));
    }

    #[test]
    fn a_derived_keys_file_replaces_the_base_ring() {
        let dir = tempfile::tempdir().unwrap();
        let key = |kid: &str| {
            gateway_core::ns::jwt::private_jwk(kid, &gateway_core::ns::jwt::signing_key(&[1; 32]))
                .to_string()
        };
        std::fs::write(dir.path().join("base.jsonl"), key("old")).unwrap();
        std::fs::write(dir.path().join("new.jsonl"), key("new")).unwrap();
        std::fs::write(
            dir.path().join("base.toml"),
            format!(
                "[ns.a]\nauth = \"jwt\"\nmax_ttl = \"1d\"\nkeys_file = \"{}\"\n",
                dir.path().join("base.jsonl").display()
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("here.toml"),
            format!(
                "extends = \"base.toml\"\n[ns.a]\nkeys_file = \"{}\"\n",
                dir.path().join("new.jsonl").display()
            ),
        )
        .unwrap();
        let config = Config::load(&dir.path().join("here.toml")).unwrap();
        let NsAuth::Jwt(auth) = &config.namespaces["a"].auth else {
            panic!("jwt expected")
        };
        assert_eq!(auth.ring.kids(), ["new"]);
    }

    /// 書いてあれば、合っているものだけ通す。
    ///
    /// `Bearer xxx` と裸の `xxx` の両方を受けるのは、クライアントによって
    /// 送り方が違うため。
    #[test]
    fn configured_token_is_matched_both_ways() {
        let ns = Namespace {
            auth: NsAuth::token("s3cret"),
            ..Namespace::default()
        };

        for ok in ["s3cret", "Bearer s3cret"] {
            assert!(
                matches!(ns.auth.verify("n", Some(ok)), Authorization::Accepted(_)),
                "{ok}"
            );
        }
        for bad in ["", "nope", "Bearer nope", "bearer s3cret", "s3cretx"] {
            assert_eq!(
                ns.auth.verify("n", Some(bad)),
                Authorization::WrongToken,
                "{bad}"
            );
        }
        assert_eq!(
            ns.auth.verify("n", None),
            Authorization::WrongToken,
            "not identifying is treated the same as a mismatch"
        );
    }

    /// 書いていない `default` は存在しない。`/v1/...` は 404 になる。
    #[test]
    fn default_namespace_is_not_conjured_up() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"

[ns.personal]
"#,
        )
        .unwrap();

        assert!(c.namespace(DEFAULT_NAMESPACE).is_none());
        assert_eq!(
            c.namespace_names(),
            vec!["personal"],
            "only what was written is exposed"
        );
    }

    /// 経路も短い名前も空の namespace は、拒まずに名前を挙げる。
    #[test]
    fn empty_namespaces_are_named_not_rejected() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"

[ns.personal]

[ns.work]
aliases = { fast = "claude-haiku-*" }

[[ns.work.routing]]
models = ["*"]
routes = ["a"]
"#,
        )
        .unwrap();

        assert_eq!(c.namespaces_without_routing(), vec!["personal"]);
        assert_eq!(c.namespaces_without_aliases(), vec!["personal"]);
    }

    /// route から指されていない status source だけを挙げる (指されていれば挙げない)。
    #[test]
    fn lists_status_sources_no_route_names() {
        let c = parse(
            r#"
[status.sources.used]
type = "link"
page_url = "https://status.example/used"

[status.sources.unused]
type = "link"
page_url = "https://status.example/unused"

[routes.a]
provider = "anthropic"
status_source = "used"
"#,
        )
        .unwrap();

        assert_eq!(c.status_sources_without_routes(), vec!["unused"]);
    }

    /// 経路と status source の対応は読み直しで変えられないが、対応を持たない
    /// 経路の出入りは妨げない (DR-0032 決定 4)。
    #[test]
    fn only_routes_with_a_status_source_pin_the_reload() {
        const BASE: &str = r#"
[status.sources.used]
type = "link"
page_url = "https://status.example/used"

[routes.a]
provider = "anthropic"
status_source = "used"
"#;
        let before = parse(BASE).unwrap();

        let plain_route_added = parse(&format!(
            "{BASE}\n[routes.b]\nprovider = \"anthropic\"\nurl = \"https://b.example\"\n"
        ))
        .unwrap();
        assert!(before.fixed_at_start_changes(&plain_route_added).is_empty());

        let sourced_route_added = parse(&format!(
            "{BASE}\n[routes.b]\nprovider = \"anthropic\"\nstatus_source = \"used\"\n"
        ))
        .unwrap();
        let changes = before.fixed_at_start_changes(&sourced_route_added);
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].to_string(),
            r#"routes.<name>.status_source changed ({"a":"used"} -> {"a":"used","b":"used"})"#
        );
    }

    /// 断る理由には旧→新の値を添える。秘密を含みうる欄は名前だけ
    /// (DR-0032 決定 5)。
    #[test]
    fn a_fixed_change_shows_its_values_unless_they_may_hold_a_secret() {
        let before = parse("[server]\nlisten = \"127.0.0.1:11301\"\n").unwrap();
        let after = parse(
            r#"
[server]
listen = "127.0.0.1:11303"

[webhook]
base_url = "https://hooks.example/T000/B000/secret-token"
"#,
        )
        .unwrap();

        let said: Vec<String> = before
            .fixed_at_start_changes(&after)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            said,
            [
                "[server] listen changed (127.0.0.1:11301 -> 127.0.0.1:11303)",
                "[webhook] changed",
            ]
        );
    }

    #[test]
    fn reads_a_full_config() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(c.server.listen, "127.0.0.1:8317");
        assert_eq!(c.credentials.len(), 4);
        assert_eq!(c.routes.len(), 5);
        assert_eq!(ns(&c).routing.len(), 2);
        assert_eq!(c.discovery.refresh_secs, 3600, "default is 1 hour");
    }

    /// モデル一覧を手で書かない。upstream に聞くので、設定にあるのは
    /// 「隠すもの」と「特別扱いするもの」だけ。
    #[test]
    fn no_model_list_is_required() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"

[ns.default]
"#,
        )
        .unwrap();
        assert!(ns(&c).routing.is_empty());
        assert!(ns(&c).filter.exclude.is_empty());
    }

    /// 全体の exclude は全 credential に効く。
    #[test]
    fn global_exclude_hides_old_generations() {
        let c = parse(SAMPLE).unwrap();
        for hidden in [
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "claude-3-5-sonnet-20241022",
        ] {
            assert!(
                !ns(&c).allows("claude-personal", hidden, &c),
                "{hidden} is hidden"
            );
        }
        for shown in ["claude-opus-5", "claude-sonnet-5", "claude-fable-5"] {
            assert!(
                ns(&c).allows("claude-personal", shown, &c),
                "{shown} is shown"
            );
        }
    }

    /// credential ごとの exclude はその credential にだけ効く。
    #[test]
    fn per_credential_exclude_is_scoped() {
        let c = parse(SAMPLE).unwrap();
        assert!(
            !ns(&c).allows("claude-work-b", "claude-opus-5", &c),
            "fable-only, so opus is not handled"
        );
        assert!(
            ns(&c).allows("claude-work-b", "claude-fable-5", &c),
            "fable is handled"
        );
        assert!(
            ns(&c).allows("claude-personal", "claude-opus-5", &c),
            "has no effect on other credentials"
        );
    }

    #[test]
    fn unknown_credential_is_not_allowed() {
        let c = parse(SAMPLE).unwrap();
        assert!(!ns(&c).allows("no-such-credential", "claude-opus-5", &c));
    }

    /// ルーティングはパターンで書ける。最初に当たった規則を使う。
    #[test]
    fn routing_matches_by_pattern() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(
            ns(&c).routes_for("claude-fable-5", &c),
            vec!["bedrock", "claude-work-b", "claude-personal"]
        );
        assert_eq!(ns(&c).routes_for("gpt-5.6-sol", &c), vec!["cpa"]);
    }

    /// フラット配列は全 route が単独グループである従来記法として、そのまま読める。
    #[test]
    fn routing_accepts_flat_route_groups() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(
            ns(&c).route_groups_for("claude-fable-5", &c),
            vec![
                vec!["bedrock"],
                vec!["claude-work-b"],
                vec!["claude-personal"]
            ]
        );
    }

    /// 内側の配列は同格グループで、外側の文字列は単独グループとして境界を保つ。
    #[test]
    fn routing_accepts_equal_route_groups() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"
[credentials.b]
type = "claude_oauth"
[credentials.c]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[routes.b]
provider = "anthropic"
credential = "b"
[routes.c]
provider = "anthropic"
credential = "c"
[[ns.default.routing]]
models = ["model"]
routes = [["a", "b"], "c"]
"#,
        )
        .unwrap();
        assert_eq!(
            ns(&c).route_groups_for("model", &c),
            vec![vec!["a", "b"], vec!["c"]]
        );
    }

    // ---------- 使い切りの閾値 (DR-0018) ----------

    /// 割合は窓長に掛ける係数として読む。`25%` は 7d 枠なら 42 時間。
    #[test]
    fn spend_down_reads_a_percentage_against_the_window() {
        let within: WindowSpan = "25%".parse().unwrap();
        assert_eq!(within, WindowSpan::Ratio("25%".parse().unwrap()));

        const WEEK: u64 = 7 * 24 * 60 * 60;
        assert_eq!(within.seconds_in(WEEK), 42 * 60 * 60);
        // 同じ設定でも、窓が短ければ閾値も短くなる。
        assert_eq!(within.seconds_in(5 * 60 * 60), 75 * 60);
    }

    /// 絶対時間は窓長に関係なく同じ幅になる。
    #[test]
    fn spend_down_reads_an_absolute_duration() {
        let within: WindowSpan = "40h".parse().unwrap();
        assert_eq!(within, WindowSpan::Absolute(40 * 60 * 60));
        assert_eq!(within.seconds_in(7 * 24 * 60 * 60), 40 * 60 * 60);
        assert_eq!(within.seconds_in(5 * 60 * 60), 40 * 60 * 60);

        // 数 + 単位を並べた複合表記も読め、並べた分を足し合わせる。
        assert_eq!(
            "2d 6h".parse::<WindowSpan>().unwrap(),
            WindowSpan::Absolute((2 * 24 + 6) * 60 * 60)
        );
    }

    /// 割合でも時間でもない書き方は、設定を読んだ時点で拒否する。
    #[test]
    fn spend_down_rejects_anything_else() {
        for text in ["25x", "%", "", "twenty-five percent", "-1%", "101%", "40"] {
            assert!(text.parse::<WindowSpan>().is_err(), "{text}");
        }
    }

    /// 規則に書けば読め、書かなければ繰り上げない。
    #[test]
    fn spend_down_is_read_per_routing_rule() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[[ns.default.routing]]
models = ["spent-*"]
routes = ["a"]
spend_down_within = "25%"
[[ns.default.routing]]
models = ["plain-*"]
routes = ["a"]
"#,
        )
        .unwrap();
        assert_eq!(
            ns(&c).spend_down_for("spent-1"),
            Some(WindowSpan::Ratio("25%".parse().unwrap()))
        );
        assert_eq!(ns(&c).spend_down_for("plain-1"), None);
        // どの規則にも当たらないモデルは、順序を書いていないので動かさない。
        assert_eq!(ns(&c).spend_down_for("other"), None);
    }

    // ---------- 消費の上限 (DR-0019) ----------

    const WEEK: u64 = 7 * 24 * 60 * 60;

    fn capped() -> Config {
        parse(
            r#"
[credentials.a]
type = "claude_oauth"
[credentials.b]
type = "claude_oauth"
[credentials.c]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[routes.b]
provider = "anthropic"
credential = "b"
[routes.c]
provider = "anthropic"
credential = "c"
[[ns.default.routing]]
models = ["model"]
routes = [
    { route = "a", pace_cap = { ratio = "100%", step = "12h" } },
    ["b", { route = "c", pace_cap = { ratio = "80%" } }],
]
"#,
        )
        .unwrap()
    }

    /// table で書いた要素も、文字列で書いた要素と同じ位置を占める。
    ///
    /// 同格グループの中に混ぜても、グループの境界は変わらない。
    #[test]
    fn routing_accepts_attributed_routes_anywhere_a_name_goes() {
        let c = capped();
        assert_eq!(
            ns(&c).route_groups_for("model", &c),
            vec![vec!["a"], vec!["b", "c"]]
        );
        assert_eq!(ns(&c).routes_for("model", &c), vec!["a", "b", "c"]);
    }

    /// 上限は経路ごと。同格グループの中に書いた分も読める (DR-0019 §1)。
    #[test]
    fn pace_cap_is_read_per_route_including_inside_groups() {
        let c = capped();
        let outer = ns(&c).pace_cap_for("model", "a").expect("written");
        assert_eq!(outer.ratio, Some("100%".parse().unwrap()));
        assert_eq!(outer.step, Some(WindowSpan::Absolute(12 * 60 * 60)));

        let inner = ns(&c)
            .pace_cap_for("model", "c")
            .expect("written in a group");
        assert_eq!(inner.ratio, Some("80%".parse().unwrap()));
        assert_eq!(inner.step, None, "the default step applies");

        assert_eq!(ns(&c).pace_cap_for("model", "b"), None);
        // 規則に当たらないモデルには上限がない。
        assert_eq!(ns(&c).pace_cap_for("other", "a"), None);
    }

    /// 解放は書いたときだけ立つ。既定は保護 (解放しない)。
    #[test]
    fn releasing_at_spend_down_is_opt_in() {
        let c = capped();
        assert!(
            !ns(&c)
                .pace_cap_for("model", "a")
                .unwrap()
                .spend_down_release,
            "not written, so the cap holds to the end"
        );

        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[[ns.default.routing]]
models = ["model"]
routes = [{ route = "a", pace_cap = { spend_down_release = true } }]
spend_down_within = "25%"
"#,
        )
        .unwrap();
        let cap = ns(&c).pace_cap_for("model", "a").unwrap();
        assert!(cap.spend_down_release);
        // 他の欄は既定のまま書かずに済む。
        assert_eq!(cap.ratio, None);
        assert_eq!(cap.step, None);
    }

    /// 何も書かない上限は「按分線ちょうど / 窓長の 1/14 刻み」。
    #[test]
    fn an_empty_pace_cap_uses_the_defaults() {
        let cap = PaceCap::default();
        // 7d 窓なら 12 時間ごと。
        assert_eq!(cap.budget(WEEK, 0).next_step_at, 12 * 60 * 60);
        // 半分まで経てば半分。ratio 100% なので按分線ちょうど。
        assert_eq!(cap.budget(WEEK, WEEK as i64 / 2).allowed, 0.5);
    }

    /// 予算は段の上でだけ増える。同じ段にいる間は動かない。
    #[test]
    fn the_budget_grows_only_at_step_boundaries() {
        let cap = PaceCap {
            ratio: None,
            spend_down_release: false,
            step: Some(WindowSpan::Absolute(24 * 60 * 60)),
        };
        const DAY: i64 = 24 * 60 * 60;

        // 1 日目の途中はまだ 0 段目。使ってよい量はゼロ。
        let start = cap.budget(WEEK, DAY - 1);
        assert_eq!(start.allowed, 0.0);
        assert_eq!(start.next_step_at, DAY, "the budget grows one day in");

        // 2 日目に入ると 1 日ぶん = 1/7。
        let second = cap.budget(WEEK, DAY);
        assert!((second.allowed - 1.0 / 7.0).abs() < 1e-9);
        assert_eq!(second.next_step_at, 2 * DAY);

        // 2 日目のどこにいても同じ予算。
        assert_eq!(cap.budget(WEEK, 2 * DAY - 1), second);
    }

    /// ratio は予算を丸ごと絞る。按分線より手前で締める方向にだけ効く。
    #[test]
    fn the_ratio_tightens_the_whole_budget() {
        const DAY: i64 = 24 * 60 * 60;
        let cap = |ratio: &str| PaceCap {
            ratio: Some(ratio.parse().unwrap()),
            spend_down_release: false,
            step: Some(WindowSpan::Absolute(DAY as u64)),
        };
        let on_pace = cap("100%").budget(WEEK, 3 * DAY).allowed;
        let tighter = cap("80%").budget(WEEK, 3 * DAY).allowed;

        assert!((on_pace - 3.0 / 7.0).abs() < 1e-9, "the elapsed share");
        assert!((tighter - on_pace * 0.8).abs() < 1e-9);
        // 段の位置は ratio に影響されない。
        assert_eq!(
            cap("100%").budget(WEEK, 3 * DAY).next_step_at,
            cap("80%").budget(WEEK, 3 * DAY).next_step_at
        );
    }

    /// 按分線を超える貸し出しは書けない。仕事枠の保護が目的なので。
    #[test]
    fn a_ratio_above_the_pace_line_is_rejected() {
        for text in ["120%", "101%", "-1%", "1.0", "abc", ""] {
            assert!(text.parse::<Share>().is_err(), "{text}");
        }
        assert_eq!("0%".parse::<Share>().unwrap().as_fraction(), 0.0);
        assert_eq!("100%".parse::<Share>().unwrap().as_fraction(), 1.0);
    }

    /// step を割合で書くと、窓長に合わせて刻みが変わる。
    #[test]
    fn a_percentage_step_scales_to_the_window() {
        let cap = PaceCap {
            ratio: None,
            spend_down_release: false,
            step: Some(WindowSpan::Ratio("25%".parse().unwrap())),
        };
        // 7d 窓の 25 % = 42 時間ごと。
        assert_eq!(cap.budget(WEEK, 0).next_step_at, 42 * 60 * 60);
        assert_eq!(cap.budget(WEEK, 42 * 60 * 60).allowed, 0.25);
    }

    /// 窓を出た経過は窓の端で止める。予算が ratio を超えて伸びない。
    #[test]
    fn the_budget_stops_at_the_end_of_the_window() {
        let cap = PaceCap {
            ratio: None,
            spend_down_release: false,
            step: Some(WindowSpan::Ratio("50%".parse().unwrap())),
        };
        assert_eq!(cap.budget(WEEK, WEEK as i64 * 2).allowed, 1.0);
        assert_eq!(cap.budget(WEEK, -100).allowed, 0.0);
    }

    /// 予算が増えない書き方 (刻み 0) は、設定を読んだ時点で拒否する。
    #[test]
    fn a_pace_cap_that_never_grows_is_rejected() {
        for step in ["\"0%\"", "\"0s\""] {
            let err = parse(&format!(
                r#"
[credentials.a]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[[ns.default.routing]]
models = ["model"]
routes = [{{ route = "a", pace_cap = {{ step = {step} }} }}]
"#
            ))
            .unwrap_err();
            assert!(err.to_string().contains("never grow"), "{step}: {err}");
        }
    }

    /// 割合として書けない ratio は、設定を読んだ時点で拒否する。
    #[test]
    fn a_ratio_outside_the_range_is_rejected_in_the_config() {
        let err = parse(
            r#"
[credentials.a]
type = "claude_oauth"
[routes.a]
provider = "anthropic"
credential = "a"
[[ns.default.routing]]
models = ["model"]
routes = [{ route = "a", pace_cap = { ratio = "120%" } }]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("0%-100%"), "{err}");
    }

    /// グループの中にグループは書けない。ネストは同格を表す 1 段だけに限定する。
    #[test]
    fn routing_rejects_groups_nested_two_levels() {
        let err = parse(
            r#"
[[ns.default.routing]]
models = ["model"]
routes = [[["a"]]]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("routes"), "{err}");
    }

    /// 空の同格グループは候補を持たず設定ミスを隠すため、起動時に拒否する。
    #[test]
    fn routing_rejects_empty_route_groups() {
        let err = parse(
            r#"
[[ns.default.routing]]
models = ["model"]
routes = [[]]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty route group"), "{err}");
    }

    /// 規則に当たらないモデルは宣言順に試す。
    /// 新しいモデルが出ても、設定を触らずに使える。
    #[test]
    fn unmatched_models_fall_back_to_declaration_order() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(
            ns(&c).routes_for("claude-opus-6", &c),
            vec![
                "bedrock",
                "claude-personal",
                "claude-work-a",
                "claude-work-b",
                "cpa"
            ],
            "declaration order (name order, since it's a BTreeMap)"
        );
    }

    /// 上に書いた規則が勝つ。
    #[test]
    fn first_matching_rule_wins() {
        let c = parse(
            r#"
[credentials.a]
type = "claude_oauth"

[credentials.b]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"

[routes.b]
provider = "anthropic"
credential = "b"

[[ns.default.routing]]
models = ["claude-opus-5"]
routes = ["a"]

[[ns.default.routing]]
models = ["claude-*"]
routes = ["b"]
"#,
        )
        .unwrap();
        assert_eq!(
            ns(&c).routes_for("claude-opus-5", &c),
            vec!["a"],
            "a specific entry comes first"
        );
        assert_eq!(
            ns(&c).routes_for("claude-sonnet-5", &c),
            vec!["b"],
            "a broader rule comes after"
        );
    }

    /// エイリアスは設定に書いたものだけ。コードに既定は無い。
    #[test]
    fn aliases_come_only_from_config() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(ns(&c).resolved_aliases()["o"], "claude-opus-*");

        let empty = parse("[ns.default]").unwrap();
        assert!(
            ns(&empty).resolved_aliases().is_empty(),
            "none at all when unwritten"
        );
    }

    #[test]
    fn aliases_are_read_as_written() {
        let c = parse(
            r#"
[ns.default.aliases]
opus = "claude-opus-4*"
"#,
        )
        .unwrap();
        assert_eq!(ns(&c).resolved_aliases()["opus"], "claude-opus-4*");
    }

    /// 一覧を聞ける upstream と聞けない upstream。
    #[test]
    fn discovery_flavor_by_type() {
        use crate::discovery::Flavor;
        let c = parse(SAMPLE).unwrap();
        assert_eq!(
            c.routes["claude-personal"].discovery_flavor(&c),
            Some(Flavor::Anthropic)
        );
        assert_eq!(
            c.routes["bedrock"].discovery_flavor(&c),
            Some(Flavor::Bedrock)
        );
        assert_eq!(
            c.routes["cpa"].discovery_flavor(&c),
            None,
            "cannot be queried on a relay target"
        );
    }

    /// 聞けない upstream は設定に書いたモデルを使う。
    #[test]
    fn relay_declares_its_models() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(c.routes["cpa"].declared_models(), ["gpt-*"]);
        assert!(c.routes["claude-personal"].declared_models().is_empty());
    }

    #[test]
    fn unknown_credential_reference_is_rejected() {
        let err = parse(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"

[[ns.default.routing]]
models = ["m"]
routes = ["a", "typo-here"]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("typo-here"), "{err}");
    }

    #[test]
    fn empty_routing_fields_are_rejected() {
        assert!(parse("[[ns.default.routing]]\nmodels = []\nroutes = []").is_err());
        assert!(
            parse("[[ns.default.routing]]\nmodels = [\"m\"]\nroutes = []")
                .unwrap_err()
                .to_string()
                .contains('m')
        );
    }

    /// 綴り間違いを黙って無視しない。
    #[test]
    fn unknown_key_is_rejected() {
        let err = parse("[server]\nlisen = \"typo\"").unwrap_err();
        assert!(err.to_string().contains("lisen"), "{err}");
    }

    #[test]
    fn unknown_credential_type_is_rejected() {
        let err = parse("[credentials.a]\ntype = \"no_such_type\"").unwrap_err();
        assert!(err.to_string().contains("no_such_type"), "{err}");
    }

    #[test]
    fn empty_config_is_valid() {
        let c = parse("").unwrap();
        assert_eq!(
            c.server.listen, "127.0.0.1:11300",
            "the default listen address"
        );
        assert!(!c.server.disabled, "listens when unwritten");
        assert!(matches!(c.store, Store::File { dir: None }));
    }

    /// 待ち受けないと書ける。住所 (`listen`) は書いても書かなくてもよい。
    ///
    /// `--config` を省いて CLI を使うための設定に使う (DR-0013)。
    #[test]
    fn a_config_can_declare_that_it_does_not_listen() {
        let c = parse("[server]\ndisabled = true\nlisten = \"127.0.0.1:8402\"").unwrap();
        assert!(c.server.disabled);
        assert_eq!(
            c.server.listen, "127.0.0.1:8402",
            "still remains as a queryable target"
        );
    }

    /// 運用系の口 (DR-0043 決定 7) は、書かなければ unit ごとの既定の置き場、書けば
    /// その path。`~` は読み込んだ時点で開く。
    #[test]
    fn the_operations_socket_defaults_per_unit_and_can_be_written() {
        let c = parse("").unwrap();
        assert_eq!(c.server.unix, None);
        let stable = c.server.unix_path("stable");
        assert!(
            stable.ends_with("llm-gateway/daemon/http/stable.sock"),
            "{}",
            stable.display()
        );
        assert_ne!(stable, c.server.unix_path("unstable"));

        let home = std::env::var("HOME").expect("tests run with a home");
        let c = parse("[server]\nunix = \"~/gw.sock\"\n").unwrap();
        assert_eq!(
            c.server.unix_path("stable"),
            PathBuf::from(format!("{home}/gw.sock"))
        );
    }

    /// `unix` は相対パスなら `check` で断る: 台と CLI は別のディレクトリで動くので、
    /// 相対パスは両者で別の場所を指し、CLI が台に届かない。
    ///
    /// 長さでは断らない。`sun_path` (NUL 込みで macOS 104 / Linux 108 バイト) を超える
    /// path も、台と CLI は sockat で bind / connect できる。置き場の深さは運用者が
    /// 決めるので、長さで断るとその人の置き場を拒むことになる。
    #[test]
    fn an_operations_socket_path_must_be_absolute_but_may_be_long() {
        let e = parse("[server]\nunix = \"gw.sock\"\n").unwrap_err();
        let said = e.to_string();
        assert!(said.contains("[server] unix"), "{said}");
        assert!(said.contains("absolute"), "{said}");

        let long = format!("/{}/gw.sock", "a".repeat(200));
        parse(&format!("[server]\nunix = \"{long}\"\n")).unwrap();
    }

    /// 既定の path も、unit の名前が分かる所で同じ規則で見る。unit の名前が長くて既定の
    /// path が `sun_path` を超えても断らない。書いた `unix` があればそちらを見る
    /// (相対パスを書けば、名前に依らず断る)。
    ///
    /// 既定が相対パスになるのは `$HOME` が相対パスの時だけで、環境変数を試験の中で
    /// 書き換えると並行する試験に漏れるので、そこは確かめない。
    #[test]
    fn the_default_operations_socket_is_checked_with_the_unit_name() {
        let c = parse("").unwrap();
        c.server.check_unix_for("stable").unwrap();

        let long_unit = "u".repeat(200);
        c.server.check_unix_for(&long_unit).unwrap();

        let relative = Server {
            unix: Some(PathBuf::from("gw.sock")),
            ..Server::default()
        };
        let said = relative.check_unix_for("stable").unwrap_err().to_string();
        assert!(said.contains("[server] unix"), "{said}");
        assert!(said.contains("absolute"), "{said}");
    }

    /// `unix` は起動時に bind するので、読み直しでは変えられない。
    #[test]
    fn the_operations_socket_is_fixed_at_start() {
        let before = parse("").unwrap();
        let after = parse("[server]\nunix = \"/run/gw.sock\"\n").unwrap();
        let said: Vec<String> = before
            .fixed_at_start_changes(&after)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(said, ["[server] unix changed (unset -> /run/gw.sock)"]);
    }

    #[test]
    fn store_dir_can_be_overridden() {
        let c = parse("[store]\ntype = \"file\"\ndir = \"/tmp/creds\"").unwrap();
        assert_eq!(c.store.resolve_dir(), PathBuf::from("/tmp/creds"));
    }

    /// パスの欄は、書いた `~` と環境変数を読み込んだ時点で開く。
    ///
    /// 設定は dotfiles に置かれて台をまたぐので、`/Users/<誰か>/...` を
    /// 焼き込ませない。開く規則そのものは `path_expand` が持つ。
    #[test]
    fn path_fields_open_tilde_and_variables_when_read() {
        let home = std::env::var("HOME").expect("tests run with a home");
        let c = parse(
            "[server]\nbinary_path = \"~/bin/llm-gateway\"\n\n\
             [store]\ntype = \"file\"\ndir = \"$HOME/creds\"\n\n\
             [stats]\ndir = \"${XDG_STATE_HOME:-~/.local/state}/llm-gateway/stats\"\n\n\
             [webhook]\ntoken_file = \"~/hook.token\"\n",
        )
        .unwrap();

        assert_eq!(
            c.server.binary_path,
            Some(PathBuf::from(format!("{home}/bin/llm-gateway")))
        );
        assert_eq!(
            c.store.resolve_dir(),
            PathBuf::from(format!("{home}/creds"))
        );
        assert_eq!(
            c.webhook.token_file,
            PathBuf::from(format!("{home}/hook.token"))
        );

        let stats = c.stats.resolve_dir();
        assert!(stats.is_absolute(), "{}", stats.display());
        assert!(stats.ends_with("llm-gateway/stats"), "{}", stats.display());
        assert!(
            !stats.to_string_lossy().contains('~'),
            "the tilde is opened, not carried: {}",
            stats.display()
        );
    }

    /// 定まらない環境変数は、代わりが書かれていなければ名指しで落とす。
    ///
    /// 空として通すと、`~/.local` のつもりの値が根を指したまま動く。
    #[test]
    fn an_unset_variable_in_a_path_is_refused_by_name() {
        let e = parse("[server]\nbinary_path = \"$LLM_GATEWAY_NOWHERE/bin\"\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("LLM_GATEWAY_NOWHERE"), "{e}");
        assert!(e.contains("not set"), "{e}");
    }

    /// 既定は state 配下。cache ではない (消えると再ログインが要る)。
    #[test]
    fn default_store_dir_is_under_state() {
        let dir = Store::default().resolve_dir();
        let s = dir.to_string_lossy();
        assert!(s.ends_with("llm-gateway/credentials"), "{s}");
        assert!(s.contains("state"), "{s}");
    }

    #[test]
    fn discovery_interval_can_be_set() {
        let c = parse("[discovery]\nrefresh_secs = 300").unwrap();
        assert_eq!(c.discovery.refresh_secs, 300);
    }

    /// 認証情報の更新を見に行く間隔も設定で変えられる。
    #[test]
    fn credential_watch_interval_can_be_set() {
        assert_eq!(
            parse("").unwrap().discovery.watch_secs,
            60,
            "default is one minute"
        );
        let c = parse("[discovery]\nwatch_secs = 5").unwrap();
        assert_eq!(c.discovery.watch_secs, 5);
    }

    #[test]
    fn webhook_is_disabled_by_default() {
        let c = parse("").unwrap();
        assert!(c.webhook.base_url.is_none());
        assert!(
            c.webhook
                .token_file
                .ends_with("ccmsg/webhook-llm-gateway.token")
        );
    }

    #[test]
    fn webhook_destination_and_token_file_can_be_set() {
        let c = parse(
            "[webhook]\nbase_url = \"http://127.0.0.1:1234/\"\ntoken_file = \"/tmp/hook.token\"",
        )
        .unwrap();
        assert_eq!(
            c.webhook.base_url.as_deref(),
            Some("http://127.0.0.1:1234/")
        );
        assert_eq!(c.webhook.token_file, PathBuf::from("/tmp/hook.token"));
        assert_eq!(
            destinations(&c.webhook),
            vec!["http://127.0.0.1:1234/webhook/llm-gateway"]
        );
    }

    /// 送る先を読みやすく並べる。
    fn destinations(webhook: &Webhook) -> Vec<String> {
        let (urls, refused) = webhook.destinations();
        assert!(refused.is_empty(), "{refused:?}");
        urls.iter().map(|url| url.to_string()).collect()
    }

    /// 受け口は複数書ける。書いた順に、重複は 1 つに畳んで送る。
    ///
    /// 同じ知らせを全部へ流すので、どれへ送るかを選ぶ仕組みは要らない
    /// (受け取った側が自分の知らない会話を捨てる、DR-0012)。
    #[test]
    fn several_webhook_destinations_can_be_listed() {
        let c = parse(
            r#"
[webhook]
base_url = "http://127.0.0.1:1234/"
base_urls = ["http://192.168.1.5:1234", "http://127.0.0.1:1234", "http://192.168.1.6:1234/"]
"#,
        )
        .unwrap();

        assert_eq!(
            destinations(&c.webhook),
            vec![
                "http://127.0.0.1:1234/webhook/llm-gateway",
                "http://192.168.1.5:1234/webhook/llm-gateway",
                "http://192.168.1.6:1234/webhook/llm-gateway",
            ],
            "the one written twice is sent to once"
        );

        let only_list = parse(
            r#"[webhook]
base_urls = ["http://127.0.0.1:1234"]"#,
        )
        .unwrap();
        assert_eq!(
            destinations(&only_list.webhook),
            vec!["http://127.0.0.1:1234/webhook/llm-gateway"],
            "the list stands on its own"
        );

        let none = parse(
            "[webhook]
base_urls = []",
        )
        .unwrap();
        assert!(destinations(&none.webhook).is_empty());
    }

    #[test]
    fn webhook_base_path_is_preserved() {
        let c = parse("[webhook]\nbase_url = \"https://example.test/hooks\"").unwrap();
        assert_eq!(
            destinations(&c.webhook),
            vec!["https://example.test/hooks/webhook/llm-gateway"]
        );
    }

    #[test]
    fn unsafe_webhook_destinations_are_rejected() {
        for base in [
            "",
            "file:///tmp/hook",
            "https://user@example.test",
            "https://example.test?target=other",
            "https://example.test#other",
        ] {
            for source in [
                format!("[webhook]\nbase_url = {base:?}"),
                format!("[webhook]\nbase_urls = [{base:?}]"),
            ] {
                assert!(parse(&source).is_err(), "{base} was accepted");
            }
        }
    }

    /// `iss` を省けば表の名前が実効の `iss` になる。`jwks_url` へは取りに行かない
    /// (届かない宛先でも読める)。
    #[test]
    fn callers_take_the_table_name_as_iss_by_default() {
        let c = parse(
            r#"
[callers.notifier]
jwks_url = "https://notifier.invalid/.well-known/jwks.json?v=1"

[callers.operator]
jwks_url = "https://ops.invalid/jwks.json"
iss = "ops"
"#,
        )
        .unwrap();
        let notifier = &c.callers["notifier"];
        assert_eq!(notifier.iss("notifier"), "notifier");
        assert_eq!(
            notifier.jwks_url.as_str(),
            "https://notifier.invalid/.well-known/jwks.json?v=1"
        );
        assert_eq!(c.callers["operator"].iss("operator"), "ops");
        assert!(parse("").unwrap().callers.is_empty());
    }

    #[test]
    fn caller_jwks_url_must_be_plain_https() {
        for (url, said) in [
            ("http://notifier.example/jwks.json", "https"),
            ("file:///tmp/jwks.json", "https"),
            ("https://user@notifier.example/jwks.json", "userinfo"),
            ("https://user:pass@notifier.example/jwks.json", "userinfo"),
            ("https://notifier.example/jwks.json#keys", "fragment"),
        ] {
            let err = parse(&format!("[callers.notifier]\njwks_url = {url:?}\n")).unwrap_err();
            let err = err.to_string();
            assert!(err.contains(said), "{url}: {err}");
            assert!(!err.contains("pass"), "the URL is not echoed: {err}");
        }
        assert!(parse("[callers.notifier]\njwks_url = \"not a url\"\n").is_err());
        assert!(
            parse("[callers.notifier]\niss = \"n\"\n").is_err(),
            "jwks_url is required"
        );
    }

    #[test]
    fn caller_iss_must_be_unique_and_not_empty() {
        let err = parse(
            r#"
[callers.a]
jwks_url = "https://a.example/jwks.json"
iss = "b"

[callers.b]
jwks_url = "https://b.example/jwks.json"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("both use iss `b`"), "{err}");
        let err =
            parse("[callers.a]\njwks_url = \"https://a.example/j\"\niss = \"\"\n").unwrap_err();
        assert!(err.to_string().contains("iss is empty"), "{err}");
    }

    /// 読めない `jwks_url` を断る文に、URL (userinfo の秘密を含みうる) を出さない。
    #[test]
    fn an_invalid_caller_jwks_url_is_refused_without_echoing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unit.toml");
        for url in [
            "https://user:secret@%zz/jwks.json",
            "secret-relative/jwks.json",
        ] {
            std::fs::write(&path, format!("[callers.a]\njwks_url = {url:?}\n")).unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains("not a valid URL"), "{err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    /// 1 つの鍵束は 1 つの呼び手だけが指す (DR-0043 決定 6)。URL は正規化してから比べる。
    #[test]
    fn caller_jwks_url_must_be_unique() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unit.toml");
        for (a, b) in [
            (
                "https://keys.example/jwks.json",
                "https://keys.example/jwks.json",
            ),
            (
                "https://Keys.Example:443/jwks.json",
                "https://keys.example/jwks.json",
            ),
        ] {
            std::fs::write(
                &path,
                format!("[callers.a]\njwks_url = {a:?}\n\n[callers.b]\njwks_url = {b:?}\n"),
            )
            .unwrap();
            let err = Config::load(&path).unwrap_err().to_string();
            assert!(err.contains("have the same jwks_url"), "{a} / {b}: {err}");
        }
        std::fs::write(
            &path,
            "[callers.a]\njwks_url = \"https://keys.example/a.json\"\n\n[callers.b]\njwks_url = \"https://keys.example/b.json\"\n",
        )
        .unwrap();
        assert_eq!(Config::load(&path).unwrap().callers.len(), 2);
    }

    /// 呼び手の名前は `[ns.<name>]` (自動の鍵) と同じ規則。
    #[test]
    fn caller_names_follow_the_file_name_rule() {
        for name in ["", ".hidden", "..", "a/b", "a b", "名前"] {
            let source = format!("[callers.{name:?}]\njwks_url = \"https://a.example/j\"\n");
            let err = parse(&source).unwrap_err();
            assert!(err.to_string().contains("caller name"), "{name}: {err}");
        }
        assert!(parse("[callers.\"a.b_c-1\"]\njwks_url = \"https://a.example/j\"\n").is_ok());
    }

    #[test]
    fn unknown_caller_key_is_rejected() {
        let err =
            parse("[callers.a]\njwks_url = \"https://a.example/j\"\naud = \"x\"\n").unwrap_err();
        assert!(err.to_string().contains("aud"), "{err}");
    }

    /// `[callers]` は読み直しで差し替えられる (DR-0043 決定 6)。
    #[test]
    fn callers_do_not_pin_the_reload() {
        let before = parse("").unwrap();
        let after = parse("[callers.a]\njwks_url = \"https://a.example/j\"\n").unwrap();
        assert!(before.fixed_at_start_changes(&after).is_empty());
        assert!(after.fixed_at_start_changes(&before).is_empty());
    }

    #[test]
    fn unknown_webhook_key_is_rejected() {
        let err = parse("[webhook]\nurl = \"http://127.0.0.1:1234\"").unwrap_err();
        assert!(err.to_string().contains("url"), "{err}");
    }

    #[test]
    fn round_trips_through_toml() {
        let original = parse(SAMPLE).unwrap();
        let again = parse(&toml::to_string(&original).unwrap()).unwrap();
        assert_eq!(ns(&again).routing.len(), ns(&original).routing.len());
        assert_eq!(ns(&again).filter.exclude, ns(&original).filter.exclude);
        assert_eq!(
            ns(&again).routes_for("claude-fable-5", &again),
            ns(&original).routes_for("claude-fable-5", &original)
        );
    }
    /// `keepalive` は sub にも書ける (DR-0027 決定 5)。
    ///
    /// 送るのは gateway 自身なので、応答を返す相手を当てにしない — 呼ばれた
    /// きり黙る subagent でも成立する。
    #[test]
    fn sub_may_ask_for_keepalive_too() {
        let config = parse(
            r#"
[[ns.work.cache]]
models = ["*"]
sub = "keepalive"
"#,
        )
        .unwrap();
        assert_eq!(
            config.namespace("work").unwrap().cache[0].sub,
            CacheStrategy::Keepalive
        );
    }
}

#[cfg(test)]
mod example_tests {
    use super::tests::ns;
    use super::*;

    /// 配る雛形が実際に読めるか。
    ///
    /// 壊れていると `just init-config` の直後に起動できず、初めて使う人が
    /// 最初につまずく。設定の書き方を変えたときに追従を忘れやすい。
    #[test]
    fn shipped_example_is_valid() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dist/config.example.toml"
        );
        let raw = std::fs::read_to_string(path).expect("dist/config.example.toml is required");
        let config: Config = toml::from_str(&raw).expect("the template is broken");
        config
            .validate()
            .expect("a reference in the template is broken");

        // 使い方を示す要素が一通り入っているか。
        assert!(
            !ns(&config).filter.exclude.is_empty(),
            "an example of hiding"
        );
        assert!(!ns(&config).routing.is_empty(), "an example of routing");
        assert!(
            !ns(&config).aliases.is_empty(),
            "an example of a short name"
        );
        assert!(
            !ns(&config).auth.is_open(),
            "following the template as-is enables auth (unset means deny-all, so the example is needed)"
        );
        assert!(
            config
                .routes
                .values()
                .any(|route| !route.exclude().is_empty()),
            "an example of a per-credential restriction"
        );
        assert!(
            config
                .routes
                .values()
                .any(|route| !route.declared_models().is_empty()),
            "an example of declaring the models a relay handles"
        );
    }

    /// 雛形にモデル一覧を書かない。
    ///
    /// 一覧は upstream に聞くのが本筋で、雛形が手書きの例を示すと
    /// そちらに引きずられる。
    #[test]
    fn example_does_not_hardcode_a_model_list() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../dist/config.example.toml"
        );
        let raw = std::fs::read_to_string(path).unwrap();
        assert!(
            !raw.contains("[models."),
            "a legacy-format model definition remains"
        );
    }

    /// `keepalive_horizon` は時間でも、分岐時間に対する比率でも書ける。
    #[test]
    fn the_keepalive_horizon_is_written_as_hours_or_as_a_share() {
        let config: Config = toml::from_str(
            r#"
[[ns.default.cache]]
models = ["a*"]
main = "keepalive"
keepalive_horizon = "12h"

[[ns.default.cache]]
models = ["b*"]
main = "keepalive"
keepalive_horizon = 0.3

[[ns.default.cache]]
models = ["c*"]
main = "keepalive"
keepalive_horizon = 1

[[ns.default.cache]]
models = ["d*"]
main = "keepalive"
"#,
        )
        .expect("both forms parse");

        let rules = &config.namespace(DEFAULT_NAMESPACE).unwrap().cache;
        assert_eq!(
            rules[0].keepalive_horizon,
            Some(KeepaliveHorizon::Fixed(Duration::from_secs(12 * 60 * 60)))
        );
        assert_eq!(
            rules[1].keepalive_horizon,
            Some(KeepaliveHorizon::Ratio(0.3))
        );
        assert_eq!(
            rules[2].keepalive_horizon,
            Some(KeepaliveHorizon::Ratio(1.0)),
            "a whole number is a share too"
        );
        assert_eq!(
            rules[3].keepalive_horizon, None,
            "unwritten stays unwritten; the default applies where it is read"
        );
    }

    /// 書き方が読めない上限は、読み込みの時点で断る。
    #[test]
    fn an_unreadable_keepalive_horizon_is_refused() {
        for written in [
            "\"12m\"",
            "\"h\"",
            "\"0h\"",
            "\"twelve hours\"",
            "0",
            "-0.5",
        ] {
            let raw = format!(
                r#"
[[ns.default.cache]]
models = ["*"]
main = "keepalive"
keepalive_horizon = {written}
"#
            );
            assert!(
                toml::from_str::<Config>(&raw).is_err(),
                "{written} is not a horizon"
            );
        }
    }

    /// 比率は、そのモデルの分岐時間から時間へ直る。
    ///
    /// 分岐時間 = (1 時間 write ÷ cache read) × 55 分。Fable 5.1 は read が
    /// 安い (input の 0.025 倍) ので、同じ比率でも長く見張ることになる。
    #[test]
    fn a_share_becomes_hours_through_the_price_of_the_model() {
        let hours = |horizon: KeepaliveHorizon, model: &str| {
            horizon
                .resolve(crate::preset::pricing::for_model(model).as_ref())
                .map(|horizon| (horizon.as_secs_f64() / 3600.0 * 10.0).round() / 10.0)
        };

        assert_eq!(
            hours(KeepaliveHorizon::Ratio(0.3), "claude-fable-5-1"),
            Some(22.0),
            "80 pings' worth of break-even, three tenths of it"
        );
        assert_eq!(
            hours(KeepaliveHorizon::Ratio(0.3), "claude-opus-5"),
            Some(5.5)
        );
        assert_eq!(
            hours(
                KeepaliveHorizon::Fixed(Duration::from_secs(9 * 60 * 60)),
                "claude-opus-5"
            ),
            Some(9.0),
            "hours are hours whatever the model costs"
        );
    }

    /// 分岐時間は単価表の 1 時間 write の単価から出し、input の倍率では起こさない。
    ///
    /// 単価表は「倍率でなく実値で持つ」方針で、1 時間 write が input の 2 倍で
    /// ない upstream の行も同じ表に並ぶ。ここで input x 2 を使うと、表に書いた
    /// 1 時間 write の値と食い違った分岐時間で送り直し続けることになる。
    ///
    /// 試験の単価は input $1・1 時間 write $3 (input の 3 倍)・cache read $0.10。
    /// 分岐時間は 3 / 0.1 = 30 回ぶん x 55 分 = 27.5 時間で、input x 2 から
    /// 起こすと 20 回ぶん = 18.3 時間になる。比率 0.3 は 8.25 時間。
    #[test]
    fn the_break_even_follows_the_one_hour_write_price_not_a_multiple_of_input() {
        let pricing = |rates: &[(TokenKind, f64)]| Pricing {
            rates: rates.iter().cloned().collect(),
            ..Default::default()
        };
        // 割り算の誤差を拾わないよう、時間は 100 分の 1 で丸めて比べる。
        let hours = |duration: Option<Duration>| {
            duration.map(|d| (d.as_secs_f64() / 3600.0 * 100.0).round() / 100.0)
        };

        let tripled = pricing(&[
            (TokenKind::input(), 1.0),
            (TokenKind::input_cache_creation_1h(), 3.0),
            (TokenKind::input_cache_read(), 0.1),
        ]);
        assert_eq!(
            hours(KeepaliveHorizon::breakeven(Some(&tripled))),
            Some(27.5)
        );
        assert_eq!(
            hours(KeepaliveHorizon::Ratio(0.3).resolve(Some(&tripled))),
            Some(8.25)
        );

        // 1 時間 write の単価が無ければ分岐時間は出ない。input と cache read が
        // あっても、倍率を仮定して埋めない (推測した分岐時間で送り直さない)。
        let without_one_hour = pricing(&[
            (TokenKind::input(), 1.0),
            (TokenKind::input_cache_creation(), 1.25),
            (TokenKind::input_cache_read(), 0.1),
        ]);
        assert_eq!(KeepaliveHorizon::breakeven(Some(&without_one_hour)), None);
        assert_eq!(
            KeepaliveHorizon::Ratio(0.3).resolve(Some(&without_one_hour)),
            None
        );
        // 時間で書いた上限は単価に依らない。
        assert_eq!(
            KeepaliveHorizon::Fixed(Duration::from_secs(3600)).resolve(Some(&without_one_hour)),
            Some(Duration::from_secs(3600))
        );
    }

    /// TTL 別の cache write を表に持たない行 (OpenAI の gpt-6 系) は、比率を
    /// 時間に直せないモデルとして挙がる。
    ///
    /// 単価表に行があることと、分岐時間が出せることは別。行の有無で判定すると、
    /// 警告せずに既定の長さへ落ちる。
    #[test]
    fn a_model_without_a_one_hour_write_price_is_named_for_a_share() {
        let config: Config = toml::from_str(
            r#"
[routes.mixed]
provider = "anthropic"
url = "http://127.0.0.1:8317"
models = ["gpt-6-sol", "claude-opus-5"]

[[ns.default.cache]]
models = ["*"]
main = "keepalive"
keepalive_horizon = 0.3
"#,
        )
        .unwrap();

        assert!(crate::preset::pricing::for_model("gpt-6-sol").is_some());
        assert_eq!(
            config.keepalive_horizon_without_pricing(&|model| {
                KeepaliveHorizon::breakeven(crate::preset::pricing::for_model(model).as_ref())
                    .is_some()
            }),
            vec![("default", "gpt-6-sol")]
        );
    }

    /// 単価を知らないモデルでは、比率は時間に直せない。
    #[test]
    fn a_share_needs_a_price_to_mean_anything() {
        assert_eq!(KeepaliveHorizon::Ratio(0.3).resolve(None), None);
        assert_eq!(
            KeepaliveHorizon::Ratio(0.3)
                .resolve(crate::preset::pricing::for_model("some-local-model").as_ref()),
            None
        );

        let config: Config = toml::from_str(
            r#"
[routes.local]
provider = "anthropic"
url = "http://127.0.0.1:8317"
models = ["some-local-model", "claude-opus-5"]

[[ns.default.cache]]
models = ["*"]
main = "keepalive"
keepalive_horizon = 0.3
"#,
        )
        .unwrap();

        assert_eq!(
            config.keepalive_horizon_without_pricing(&|model| {
                crate::preset::pricing::for_model(model).is_some()
            }),
            vec![("default", "some-local-model")],
            "only the model without a price is named"
        );
    }
}
