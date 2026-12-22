//! リクエスト 1 本を捌く。
//!
//! モデル名から経路を選び、上から試して、通ったものの応答をそのまま返す。
//! 切り替えられるのは**クライアントへ 1 バイトも書く前**まで。応答を流し
//! 始めた後で upstream が切れても、HTTP のやり直しはできない。
//!
//! 経路がどうなっているか (断られた印・枠・様子見) は経路自身が持つ
//! (DR-0014 §3)。ここに経路の名前を鍵にした表は無く、通った / 断られたを
//! その経路へ伝えるだけ。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::cache::{self, keepalive};
use crate::config::{CacheRule, CacheStrategy, Config};
use crate::credential::oauth::{self, WebAuthorization};
use crate::credential::time::{now_unix, now_unix_ms, to_unix_secs};
use crate::credential::{Credential, CredentialId, CredentialPersistence, CredentialStore, Kind};
use crate::denial::Probing;
use crate::egress::{self, EgressRequest, Headers, RequestShape, Response, SentResponse};
use crate::error::UpstreamAttempt;
use crate::events::{self, Events};
use crate::exchange;
use crate::metering::{Pricing, PricingSource, TokenKind, TokenUsage, UsageObserver};
use crate::provider::{Admission, Preset, ProbeRequest, RequestOrigin};
use crate::quota::history::UsageHistory;
use crate::quota::{self, QuotaLimit, QuotaStore, Snapshot};
use crate::router::{Crossing, NamespaceView, Route, Router, Selection, ThinkingSession};
use crate::session;
use crate::sessions;
use crate::stats::{self, Stats};
use crate::thinking_sources::ThinkingSources;
use crate::{Error, Result};

pub struct Gateway<P: CredentialPersistence> {
    router: Arc<Router>,
    credentials: CredentialStore<P>,
    http: reqwest::Client,
    refresh_interval: std::time::Duration,
    /// 認証情報が書き換わっていないかを見に行く間隔。
    watch_interval: std::time::Duration,
    /// 枠の観測を再起動を跨いで持つ置き場。裏で走る仕事とも共有する。
    usage: Arc<QuotaStore>,
    /// 枠ごとの利用率の推移 (DR-0044)。枠が動くたびに 1 行、その間に流した
    /// トークンを添えて貯める。裏で走る枠照会とも共有する。
    usage_history: Arc<UsageHistory>,
    /// 枠照会 API を定期的に聞く周期 (DR-0044 決定 9)。0 なら聞かない。
    quota_poll_interval: std::time::Duration,
    /// 定期の照会で、周期ごとにどの credential へ聞くか。
    quota_poll: quota::poll::Schedule,
    stats: Arc<Stats>,
    /// 転送のたびに起きたことを見ている人へ流す口 (DR-0012)。
    ///
    /// router も同じ口を持つ (自前で返す 429 を流すため)。
    events: Arc<Events>,
    /// 止まった会話へ、最後に転送した本文を送り直す役 (DR-0027)。
    ///
    /// 送る相手は upstream で、1 リクエストで完結する — 届け先も戻りも
    /// 要らない。
    keepalive: Arc<keepalive::Keepalive>,
    /// 時限つきの一時ダンプの系列 (DR-0038)。制御口が始め、受け口が書く。
    dumps: Arc<crate::dump::Dumps>,
    /// 登録した行き先への無変換の中継 (DR-0030 §2)。
    passthrough: crate::passthrough::Passthrough,
    status: crate::status::Manager,
    web_logins: Mutex<HashMap<String, WebLoginSession>>,
    /// 自動の鍵を入れ替える仕事を起こす口 (DR-0037 §13)。設定の読み直しで鳴らす。
    key_rotation: Arc<tokio::sync::Notify>,
    /// 運用系の口の呼び手の鍵 (DR-0043 決定 5)。定期の取り直しの仕事と共有する。
    caller_keys: Arc<crate::caller_keys::CallerKeys>,
    /// 呼び手の token の `jti` の使用済み集合 (DR-0043 決定 4)。unit ごとに持つ。
    caller_jtis: gateway_core::caller::JtiSet,
}

/// 設定として通るが、書き落としの疑いがある箇所を挙げる。
///
/// 起動時と読み直しの両方で言う。読み直しで書き落としを持ち込んでも、
/// 黙って効かせない。
fn warn_about_gaps(config: &Config) {
    let unrouted = config.namespaces_without_routing();
    if !unrouted.is_empty() {
        warn!(
            namespaces = %unrouted.join(", "),
            "no routing rule is written; every model falls back to the declared order of credentials"
        );
    }
    let unaliased = config.namespaces_without_aliases();
    if !unaliased.is_empty() {
        warn!(
            namespaces = %unaliased.join(", "),
            "no short name of its own is written"
        );
    }

    for (ns_name, model) in config.keepalive_horizon_without_pricing(&|model| {
        crate::config::KeepaliveHorizon::breakeven(
            crate::preset::pricing::for_model(model).as_ref(),
        )
        .is_some()
    }) {
        warn!(
            namespace = ns_name,
            model,
            hours = crate::config::DEFAULT_KEEPALIVE_HORIZON.as_secs() / 3600,
            "no 1-hour cache write or cache read price is known for this model, so the keepalive horizon falls back to the default"
        );
    }
}

/// 読み直しの後にモデルの一覧を取り直す時間の上限。
///
/// 読み直しは命じた人が結果を待っている。upstream が応じないまま待ち続けると、
/// 差し替えは済んでいるのに返事が返らない。
const RELOAD_REFRESH_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// 読み直しが済んだ結果。
#[derive(Debug, Default)]
pub struct ReloadOutcome {
    /// 差し替えは済んだが、気に留めてほしいこと (一覧を取り直せなかった経路など)。
    pub warnings: Vec<String>,
}

/// 設定を読み直せなかった理由。
#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    /// 起動時に掴んだ欄が変わっている (DR-0032 決定 4)。旧設定のまま走り続けている。
    #[error(
        "{}; these are fixed when the unit starts, so the configuration was not reloaded. restart the unit to apply them",
        changes.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
    )]
    RestartRequired {
        changes: Vec<crate::config::FixedChange>,
    },
}

impl ReloadError {
    /// 断った理由になった欄の名前。
    pub fn fields(&self) -> Vec<&'static str> {
        match self {
            Self::RestartRequired { changes } => changes.iter().map(|c| c.field).collect(),
        }
    }
}

impl<P: CredentialPersistence> Gateway<P> {
    pub fn new(config: &Config, persistence: P) -> Result<Self> {
        let http = reqwest::Client::builder()
            // upstream の応答は長い。生成が続く限り待つ必要があるので、
            // 全体のタイムアウトは置かない。接続だけ短く切る。
            .connect_timeout(std::time::Duration::from_secs(10))
            // Design rationale: keepalive をライブラリ既定 (無効) に任せない。
            // 全体のタイムアウトを置かない以上、コネクションが生きているか
            // どうかは誰かが確かめないと、経路上の NAT/LB に黙って切られた
            // ことに気づくのが「次に何か流そうとした時」まで遅れる。生成の
            // 待ち時間と区別が付かないので、待ち続けたまま止まる。
            //
            // 20 秒に置くのは、よくあるアイドル切断 (30〜60 秒級) より十分
            // 手前で叩いて、経路上の対応表を保たせたいため。握っている
            // コネクションは経路の本数ぶんしかないので、この間隔でも
            // 流れるパケットは無視できる。
            .tcp_keepalive(std::time::Duration::from_secs(20))
            // 応答が無い側は 10 秒おきに 3 回まで。既定 (macOS なら 75 秒 ×
            // 8 回) だと死んだ接続を掴んだまま 10 分粘ることになる。
            .tcp_keepalive_interval(std::time::Duration::from_secs(10))
            .tcp_keepalive_retries(3)
            // upstream とは ALPN で h2 になる。
            // TCP の keepalive は TLS の下を通るので、中身のバイト数
            // でアイドルを測る類の LB からは「無音」のままに見える。h2 の
            // PING は TLS の上に乗るので、そちらにも生きていると伝わり、
            // かつ TCP は生きたまま h2 が応じない状態も掴める。
            .http2_keep_alive_interval(std::time::Duration::from_secs(20))
            .http2_keep_alive_timeout(std::time::Duration::from_secs(10))
            // 転送していない間も打つ。使い回し待ちで寝ている接続が黙って
            // 死んでいると、次の転送がそれを掴んで落ち、経路を切り替えた
            // 扱いになって別の認証情報へ流れてしまう。
            .http2_keep_alive_while_idle(true)
            .build()
            .map_err(|e| Error::Internal(format!("could not build the HTTP client: {e}")))?;

        warn_about_gaps(config);

        // 知らせの口は 1 本。発火は各経路と router、束ねるのはここ (DR-0014 §3)。
        let events = Arc::new(Events::new());
        let router = Arc::new(Router::new(
            config.clone(),
            Arc::clone(&events),
            // 兄弟の unit と共有する走行状態なので keepalive と同じ置き場 (DR-0035 §6)。
            ThinkingSources::open(config.stats.resolve_dir()),
        ));
        // 控えは待ち受けごとに分けない。兄弟は同じ置き場を共有し、系列の
        // `.lock` を掴んだ 1 台だけが撫でる (DR-0027 決定 3)。
        let keepalive = Arc::new(keepalive::Keepalive::new(
            config.stats.resolve_dir(),
            Arc::clone(&events),
            Arc::new(RouterReach(Arc::clone(&router))),
            config.stats.uncached_limits(),
        ));

        // 書き手の名前に待ち受け先を使う。同じ置き場を別ポートの gateway と
        // 共有しても、互いのファイルを書かない (DR-0011)。
        let stats = Arc::new(Stats::new(
            config.stats.resolve_dir(),
            &config.server.listen,
        ));
        // 推移も同じ置き場の下・同じ書き手の名前で持つ。日次集計の器が積んだ
        // トークンを読んで、枠が動いた間の量を添える (DR-0044)。
        let usage_history = Arc::new(UsageHistory::new(
            config.stats.resolve_dir().join(quota::history::DIR),
            &config.server.listen,
            Arc::clone(&stats),
        ));

        let gateway = Self {
            refresh_interval: std::time::Duration::from_secs(config.discovery.refresh_secs),
            watch_interval: std::time::Duration::from_secs(config.discovery.watch_secs),
            router,
            stats,
            credentials: CredentialStore::new(persistence, http.clone()),
            http,
            // 利用状況も同じ置き場・同じ書き手の名前で持つ (DR-0007)。
            usage: Arc::new(QuotaStore::new(
                config.stats.resolve_dir(),
                &config.server.listen,
            )),
            usage_history,
            quota_poll_interval: config.stats.quota_poll_interval,
            quota_poll: quota::poll::Schedule::new(config.stats.quota_poll_interval),
            keepalive,
            events,
            // 兄弟の unit と共有する走行状態の置き場 (DR-0038 決定 6)。
            dumps: Arc::new(crate::dump::Dumps::new(&config.stats.resolve_dir())),
            passthrough: crate::passthrough::Passthrough::new(config)?,
            status: crate::status::Manager::new(config),
            web_logins: Mutex::new(HashMap::new()),
            key_rotation: Arc::new(tokio::sync::Notify::new()),
            caller_keys: Arc::new(crate::caller_keys::CallerKeys::new(Arc::new(
                crate::caller_keys::HttpFetcher::new()?,
            ))),
            caller_jtis: gateway_core::caller::JtiSet::new(),
        };
        gateway.track_callers();
        Ok(gateway)
    }

    /// 呼び手の鍵を取る口を差し替える (試験用)。持っていた鍵は捨てる。
    pub fn set_jwks_fetcher(&mut self, fetcher: Arc<dyn crate::caller_keys::FetchJwks>) {
        self.caller_keys = Arc::new(crate::caller_keys::CallerKeys::new(fetcher));
        self.track_callers();
    }

    /// 走っている設定の `[callers]` の `jwks_url` を、取りに出ずに鍵のキャッシュに載せる
    /// (起動時の取得の前に来た request も取り直せるように)。
    fn track_callers(&self) {
        self.caller_keys
            .track(|| crate::caller_keys::jwks_urls(&self.router.active().config().callers));
    }

    /// `[callers]` の全呼び手の鍵を取る (DR-0043 決定 5)。起動時、待ち受ける前に 1 回
    /// 呼ぶ。取れなかった呼び手はログに出し、最初の request で取り直す (起動は止めない)。
    pub async fn fetch_caller_keys(&self) {
        self.caller_keys
            .sync(
                || crate::caller_keys::jwks_urls(&self.router.active().config().callers),
                true,
                now_unix(),
            )
            .await;
    }

    /// 呼び手の鍵の定期の取り直しを始める (DR-0043 決定 5)。最初の回は
    /// [`crate::caller_keys::PERIOD_SECS`] 後 (起動時の分は [`Self::fetch_caller_keys`])。
    /// task の handle は持たず、プロセスが終わるまで回す ([`Self::start_key_rotation`] と同じ)。
    pub fn start_caller_keys(&self) {
        tokio::spawn(crate::caller_keys::run(
            Arc::clone(&self.router),
            Arc::clone(&self.caller_keys),
            now_unix().saturating_add(crate::caller_keys::PERIOD_SECS),
        ));
    }

    /// 運用系の口の request の呼び手を確かめる (DR-0043 決定 4・6)。
    ///
    /// - `authorization`: `Authorization` の値 (無ければ `None`)
    /// - `method` / `path`: 受けた request の method と path (query を含めない)
    /// - `clock`: 今の unix 秒を返す時計 (本番は [`now_unix`])。確かめるたびに読む
    ///
    /// 走っている設定の `[callers]` が空なら確かめずに `Ok(None)` (この unit の運用系の
    /// 口は無認証)。空でなければ、通った呼び手か落ちた段を返す。`kid` が呼び手の鍵に
    /// 無いか呼び手の鍵が stale なら、その呼び手の `jwks_url` を取り直して (間隔の下限の
    /// 内なら取り直さずに) もう 1 度だけ確かめる (DR-0043 決定 5)。落ちた段はログにも
    /// 応答にも出さないので、呼び出し側が段をログに出し、応答は
    /// [`gateway_core::caller::Reason::status`] ごとの固定文にする。
    pub async fn verify_caller(
        &self,
        authorization: Option<&[u8]>,
        method: &str,
        path: &str,
        clock: impl Fn() -> i64,
    ) -> std::result::Result<Option<gateway_core::caller::Verified>, gateway_core::caller::Reason>
    {
        use gateway_core::caller::{self, Reason};

        let active = self.router.active();
        let callers = &active.config().callers;
        if callers.is_empty() {
            return Ok(None);
        }
        let audience = caller::audience(method, path);
        let now = clock();
        let mut refetch = None;
        let first = caller::verify(
            authorization,
            &audience,
            now,
            |iss, kid| self.resolve_caller(callers, iss, kid, now, &mut refetch),
            &self.caller_jtis,
        );
        let (Err(Reason::UnknownKid | Reason::KeysStale), Some(url)) = (&first, refetch) else {
            return first.map(Some);
        };
        if !self.caller_keys.refetch_for_request(&url, now).await {
            return first.map(Some);
        }
        // 確かめ直す時点の時刻で見る。入口の時刻のままだと、`exp` 直前の token が取得の
        // 待ち (最大 [`crate::caller_keys::FETCH_TIMEOUT`]) の分だけ長く通る。
        let now = clock();
        caller::verify(
            authorization,
            &audience,
            now,
            |iss, kid| self.resolve_caller(callers, iss, kid, now, &mut None),
            &self.caller_jtis,
        )
        .map(Some)
    }

    /// `iss` の呼び手を `callers` から引き、その呼び手の鍵だけから `kid` を引く。
    /// `kid` が無いか鍵が stale だった時は、その呼び手の `jwks_url` を `refetch` に残す。
    fn resolve_caller(
        &self,
        callers: &std::collections::BTreeMap<String, crate::config::Caller>,
        iss: &str,
        kid: &str,
        now: i64,
        refetch: &mut Option<url::Url>,
    ) -> std::result::Result<gateway_core::caller::Resolved, gateway_core::caller::Missing> {
        use gateway_core::caller::{Missing, Resolved};

        let (name, found) = callers
            .iter()
            .find(|(name, found)| found.iss(name) == iss)
            .ok_or(Missing::UnknownIss)?;
        let key = self
            .caller_keys
            .lookup(&found.jwks_url, kid, now)
            .inspect_err(|missing| {
                if matches!(missing, Missing::UnknownKid | Missing::Stale) {
                    *refetch = Some(found.jwks_url.clone());
                }
            })?;
        Ok(Resolved {
            caller: name.clone(),
            iss: found.iss(name).to_owned(),
            key,
        })
    }

    /// Web login の対象として宣言された credential 一覧。
    pub fn login_credentials(&self) -> Vec<(String, &'static str)> {
        self.router
            .active()
            .config()
            .credentials
            .iter()
            .map(|(name, spec)| (name.clone(), spec.type_name()))
            .collect()
    }

    /// Web login を開始し、state/verifier を 10 分だけ保持する。
    pub fn begin_web_login(
        &self,
        name: &str,
        required_type: &str,
        auth: WebAuthorization,
        now: i64,
    ) -> Result<String> {
        let active = self.router.active();
        let Some(spec) = active.config().credentials.get(name) else {
            return Err(Error::Credential {
                id: name.to_owned(),
                reason: "not configured".into(),
            });
        };
        if spec.type_name() != required_type {
            return Err(Error::Login {
                reason: format!(
                    "web login is unavailable for credential type {}",
                    spec.type_name()
                ),
            });
        }
        let url = auth.url().to_owned();
        let state = auth.state().to_owned();
        let mut sessions = self.web_logins.lock().unwrap();
        sessions.retain(|_, session| session.expires_at > now);
        sessions.insert(
            state,
            WebLoginSession {
                name: name.to_owned(),
                expires_at: now + 600,
                auth,
            },
        );
        Ok(url)
    }

    /// state を単回消費する。state 無しなら同じ credential の現行セッションを使う。
    pub fn take_web_login(
        &self,
        name: &str,
        state: Option<&str>,
        now: i64,
    ) -> Result<WebAuthorization> {
        let mut sessions = self.web_logins.lock().unwrap();
        let key = state
            .map(str::to_owned)
            .or_else(|| {
                sessions
                    .iter()
                    .find(|(_, s)| s.name == name && s.expires_at > now)
                    .map(|(k, _)| k.clone())
            })
            .ok_or_else(|| Error::Login {
                reason: "no active login session; start login again".into(),
            })?;
        let session = sessions.remove(&key).ok_or_else(|| Error::Login {
            reason: "login state is invalid or has already been used".into(),
        })?;
        if session.name != name || session.expires_at <= now {
            return Err(Error::Login {
                reason: "login session has expired or does not match this credential".into(),
            });
        }
        Ok(session.auth)
    }

    pub async fn save_web_login(
        &self,
        name: &str,
        kind: Kind,
        tokens: &oauth::Tokens,
    ) -> Result<()> {
        self.credentials
            .save_login(&CredentialId::new(name), kind, tokens)
            .await?;
        Ok(())
    }

    /// 使用量の日次集計。
    ///
    /// 受け取り口が応答の観測に積み先として渡すのに使う。閲覧の報告は
    /// [`Self::stats_report`] から取る。
    pub fn stats(&self) -> &Arc<Stats> {
        &self.stats
    }

    /// 日次集計の報告を作る (DR-0011)。
    ///
    /// USD は読み出しのたびに換算する。単価を知っているのは答えた経路の
    /// provider なので、集計の器には引き当て役を渡す (DR-0014 §4)。
    pub fn stats_report(&self, days: usize, now_ms: i64) -> stats::Report {
        self.stats
            .report(days, now_ms, &RoutePricing(&self.router.active()))
    }

    /// 登録した行き先へ無変換で中継する (DR-0030 §2)。結果は知らせにも流す。
    pub async fn relay<S, E>(
        &self,
        request: crate::passthrough::Relay<'_, S>,
    ) -> std::result::Result<crate::passthrough::Relayed, crate::passthrough::Refusal>
    where
        S: futures_util::Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.passthrough.relay(&self.events, request).await
    }

    /// 中継の枠の窓を決める時計を差し替える (試験用)。
    pub fn set_passthrough_clock(&mut self, clock: crate::credential::refreshing::Clock) {
        self.passthrough.set_clock(clock);
    }

    /// 転送のたびに起きたことを流す口 (DR-0012)。
    ///
    /// 配信の口 (`/llm-gateway/events`) がここを見る。
    pub fn events(&self) -> &Arc<Events> {
        &self.events
    }

    /// 一時ダンプの歯止めと既定値 (`[dump]`、DR-0038 決定 3)。読み直しで
    /// 差し替わった値が、以後の `start` に効く。
    pub fn dump_config(&self) -> crate::config::DumpConfig {
        self.router.active().config().dump.clone()
    }

    /// 時限つきの一時ダンプ (DR-0038)。制御口が系列を始め・止め、受け口が
    /// 本文を書く。
    pub fn dumps(&self) -> &Arc<crate::dump::Dumps> {
        &self.dumps
    }

    /// 前回落とした分を読み戻す。待ち受けを始める前に 1 回だけ呼ぶ。
    ///
    /// 日次集計を読まずに数え直すと、次の保存で前回までの分を上書きして消す
    /// (DR-0011)。枠の観測を読まないと、再起動のたびに全 credential が未観測へ
    /// 戻る (DR-0007)。`now` を受けるのは、読み戻す「当日」を試験から固定するため。
    pub async fn restore(&self, now: i64) {
        self.stats.restore(now);
        self.usage.restore().await;

        // 読み戻した観測は、それを持つべき経路へ渡す。置き場はディスクとの
        // 出入りを担い、今の値は経路が持つ (DR-0014 §3)。
        let active = self.router.active();
        for (name, preset) in active.presets() {
            if let Some(snapshot) = self.usage.get(&CredentialId::new(name)).await {
                preset.restore_quota(snapshot);
            }
        }
    }

    /// 裏に渡した session の thinking の出所の書き込みを、`limit` まで待って
    /// 書き切る (DR-0035 §6)。止まる前に呼ぶ。
    pub async fn drain_thinking_sources(&self, limit: std::time::Duration) {
        self.router.drain_sources(limit).await;
    }

    /// 変わった分をディスクへ落とす。
    ///
    /// 落とし損なっても止めない — 次の周回で書き直される。
    pub async fn save(&self) {
        if let Err(e) = self.stats.flush() {
            tracing::warn!(%e, "cannot save daily totals");
        }
        if let Err(e) = self.usage.save().await {
            tracing::warn!(%e, "cannot save usage");
        }
        if let Err(e) = self.usage_history.flush() {
            tracing::warn!(%e, "cannot save the usage history");
        }
    }

    /// 応答ヘッダから読めた枠を控える。最新の 1 つ (DR-0007) と推移 (DR-0044)
    /// の両方へ渡す。ヘッダを読む場所はここを通す — 片方だけに渡すと、一覧には
    /// 出るのに推移に残らない観測ができる。
    async fn observe_usage(&self, id: &CredentialId, snapshot: Snapshot) {
        self.usage_history.observe_snapshot(id, &snapshot);
        self.usage.observe(id, snapshot).await;
    }

    /// 一定の間隔で落とし続ける。
    ///
    /// 間隔を空けるのは、1 リクエストごとに書くのが無駄だから (kawaz 裁定)。
    /// 日次集計と利用状況を同じ周回で落とすので、書き込みが重なる先は
    /// この 1 つだけになる。
    pub async fn keep_saving(&self, every: std::time::Duration) {
        let mut ticker = tokio::time::interval(every);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            self.save().await;
        }
    }

    /// upstream に一覧を聞く。起動時に 1 回呼ぶ。
    pub async fn refresh_models(&self) {
        self.router.refresh(&self.http, &self.credentials).await;
    }

    /// 一覧を取り直し続ける。
    ///
    /// 取り直す理由は 2 つある。新しいモデルが出たときに再起動せずに拾うこと
    /// (一定間隔) と、認証情報を入れ直したときに欠けた経路をすぐ戻すこと
    /// (更新を見たら即座に)。後者を間隔任せにすると、`llm-gateway login` で
    /// token を直しても最大 `refresh_secs` のあいだモデルが消えたままになる。
    pub async fn keep_models_fresh(&self) {
        self.keep_models_fresh_every(self.watch_interval, self.refresh_interval)
            .await;
    }

    /// [`Self::keep_models_fresh`] の中身。間隔を引数で受けるのは、試験から
    /// 実時間を待たずに回すため。
    async fn keep_models_fresh_every(
        &self,
        watch: std::time::Duration,
        refresh: std::time::Duration,
    ) {
        // 見に行く間隔が取り直す間隔より長いと、更新に気づくのが遅れるだけで
        // 何の役にも立たない。
        let watch = watch.min(refresh);
        let mut ticker = tokio::time::interval(watch);
        // 起動直後の 1 回目は呼び出し側が済ませている。
        ticker.tick().await;
        let mut seen = self.credential_versions();
        let mut waited = std::time::Duration::ZERO;

        loop {
            ticker.tick().await;
            waited += watch;

            let now = self.credential_versions();
            let updated = now != seen;
            seen = now;

            if updated {
                info!("credentials changed on disk; refreshing the model catalog");
            }
            if updated || waited >= refresh {
                waited = std::time::Duration::ZERO;
                self.refresh_models().await;
            }
        }
    }

    /// 一覧を聞きに行く先の認証情報の、今の版 (DR-0010)。
    ///
    /// 中身は読まない。読むと refresh token を使う判断まで巻き込むので、
    /// 「変わったか」だけを見る。版を持たない置き場では常に同じ値になり、
    /// 更新には気づけない (= 従来どおり間隔で取り直す)。
    fn credential_versions(&self) -> Vec<(CredentialId, Option<u64>)> {
        self.router
            .discovery_credentials()
            .into_iter()
            .map(|id| {
                let version = self.credentials.version(&id);
                (id, version)
            })
            .collect()
    }

    /// 設定を差し替える (DR-0032 決定 3)。
    ///
    /// `config` は読み込みと検証を済ませたもの。起動時に掴んだ欄が変わって
    /// いれば全体を断り、旧設定のまま走り続ける。走行中のリクエストは掴んだ
    /// 設定で最後まで走り、差し替えは次のリクエストから効く。
    ///
    /// 差し替えた後、新しい経路でモデルの一覧を取り直す
    /// ([`RELOAD_REFRESH_LIMIT`] まで)。取り直せなかった経路があっても
    /// 差し替えは済んでいるので `Ok` を返し、理由は `warnings` に添える —
    /// 成否は「設定が差し替わったか」で決まり、upstream の一時的な不調で
    /// 旧設定のままだと読み違えさせない。
    pub async fn reload(&self, config: Config) -> std::result::Result<ReloadOutcome, ReloadError> {
        self.reload_within(config, RELOAD_REFRESH_LIMIT).await
    }

    /// [`Self::reload`] の中身。上限を引数で受けるのは、試験から実時間を
    /// 待たずに打ち切りを通すため。
    async fn reload_within(
        &self,
        config: Config,
        refresh_limit: std::time::Duration,
    ) -> std::result::Result<ReloadOutcome, ReloadError> {
        let changes = self
            .router
            .active()
            .config()
            .fixed_at_start_changes(&config);
        if !changes.is_empty() {
            return Err(ReloadError::RestartRequired { changes });
        }
        warn_about_gaps(&config);
        self.router.reload(config).await;
        info!("reloaded the configuration");
        // `jwt` になった ns の鍵をすぐ作り、周期の変更をすぐ効かせる (DR-0037 §13)。
        self.key_rotation.notify_one();
        // 消えた呼び手の鍵を捨て、増えた (`jwks_url` が変わった) 呼び手の鍵を取る
        // (DR-0043 決定 6)。取れなくても差し替えは済んでいて、最初の request で取り直す。
        let mut warnings: Vec<String> = self
            .caller_keys
            .sync(
                || crate::caller_keys::jwks_urls(&self.router.active().config().callers),
                false,
                now_unix(),
            )
            .await
            .into_iter()
            .map(|(name, why)| {
                format!("cannot fetch the keys of [callers.{name}] ({why}); trying again on the first request")
            })
            .collect();
        warnings.extend(
            self.router
                .refresh_until(
                    &self.http,
                    &self.credentials,
                    Some(tokio::time::Instant::now() + refresh_limit),
                )
                .await,
        );
        Ok(ReloadOutcome { warnings })
    }

    /// 名前で namespace を引く。無ければ `None`。
    ///
    /// 返るのは今走っている設定の namespace で、リクエストはこれを最後まで
    /// 持ち回る。途中で設定が差し替わっても、このリクエストは同じ設定を見る。
    pub fn namespace(&self, name: &str) -> Option<NamespaceView> {
        self.router.namespace(name)
    }

    /// 公開している namespace 名。
    pub fn namespace_names(&self) -> Vec<String> {
        self.router
            .active()
            .config()
            .namespace_names()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// この namespace に見せるモデル名。
    pub async fn models(&self, ns: &NamespaceView) -> Vec<String> {
        self.router.models(ns).await
    }

    /// 同じ一覧を、codex backend の記述で返す (DR-0025 追補)。
    ///
    /// codex 経路を持たない namespace では空。`client_version` は聞きに来た
    /// クライアントが名乗った版で、upstream が見せる範囲を決める。
    pub async fn codex_models(
        &self,
        ns: &NamespaceView,
        client_version: &str,
    ) -> Result<Vec<Value>> {
        self.router
            .codex_details(&self.http, &self.credentials, ns, client_version)
            .await
    }

    /// このモデルを実際に試す順。設定の優先順のうち、扱える経路だけ。
    pub async fn route_names(&self, ns: &NamespaceView, model: &str) -> Vec<String> {
        self.router.route_names(ns, model).await
    }

    /// 転送する。
    ///
    /// 受け口が受け取った宛先と形は [`Ingress`] にまとめて渡す。
    pub async fn forward(
        &self,
        ns: &NamespaceView,
        ns_name: &str,
        received: Ingress<'_>,
        body: Value,
        headers: Vec<(String, String)>,
    ) -> Result<Forwarded> {
        self.forward_as(None, ns, ns_name, received, body, headers)
            .await
    }

    /// [`Self::forward`] に、ns 認証で通った相手を添える。知らせに `subject` / `kid`
    /// として載る (`jwt` 方式の ns だけ。それ以外は `None`)。
    pub async fn forward_as(
        &self,
        principal: Option<&gateway_core::ns::Principal>,
        ns: &NamespaceView,
        ns_name: &str,
        received: Ingress<'_>,
        body: Value,
        headers: Vec<(String, String)>,
    ) -> Result<Forwarded> {
        self.forward_dumping(principal, ns, ns_name, received, body, headers, None)
            .await
    }

    /// [`Self::forward_as`] に、一時ダンプの 1 本 (DR-0038) を添えて転送する。
    ///
    /// upstream が答えるたびに、Wire が解釈する前の本文を `dump` に通す
    /// (決定 10)。経路を替えて試し直せば、書き先も最後の応答に切り替わる。
    #[allow(clippy::too_many_arguments)]
    pub async fn forward_dumping(
        &self,
        principal: Option<&gateway_core::ns::Principal>,
        ns: &NamespaceView,
        ns_name: &str,
        received: Ingress<'_>,
        mut body: Value,
        headers: Vec<(String, String)>,
        dump: Option<&Arc<crate::dump::Capture>>,
    ) -> Result<Forwarded> {
        let Ingress { path, query, shape } = received;
        let requested = egress::model_of(&body)?.to_owned();

        // `opus` のような短い名前は、ここで実際のモデル名に直す。
        // upstream はこの名前を知らないので、ボディも書き換える。
        let model = self.router.resolve(ns, &requested).await;
        if model != requested {
            egress::rewrite_model(&mut body, &model);
        }

        let session = session::derive(&body, &headers);
        let declared = session::declared_id(&headers);
        // thinking の連なりは session と、subagent ならその agent で分ける
        // (DR-0035 §2)。subagent は main と同じ session を名乗るが、履歴は別に
        // 持つ — session だけで束ねると、別のモデルで走る subagent が main を
        // 跨ぎ扱いにする。agent を名乗らない 1 本は main の連なりに入る。
        let agent = session::agent_id(&headers);
        let prefix = events::prefix(&body);
        let series = declared
            .clone()
            .zip(prefix.clone())
            .map(|(id, prefix)| keepalive::Series {
                session_id: id,
                prefix,
            });

        // 知らせに載せる素性。会話の id はクライアントが名乗ったものを使う
        // (こちらが本文から作る affinity の鍵とは別物、DR-0012)。
        // thinking を運ぶ 1 本だけが session の出所で判定・並べ替えされる
        // (DR-0035 §3)。運ばない脇の呼び出しを混ぜると本流が毎回跨いで見える。
        let thinking = crate::thinking::carries_thinking(&body).then(|| {
            self.router
                .thinking_session(ns, &session, agent.as_deref(), &model)
        });
        let call = Call {
            principal: principal.and_then(|p| p.subject.as_deref().zip(p.kid.as_deref())),
            ns: ns_name,
            model: &model,
            session_id: declared,
            agent_id: agent.as_deref(),
            prefix,
            path,
            query,
            body: &body,
            cache: ns.cache_for(&model),
            series,
            shape,
            thinking,
            low_priority: session::low_priority(&headers),
            dump,
            sends: std::sync::atomic::AtomicU64::new(0),
        };
        let mut routes = self
            .router
            .routes_for_thinking(ns, ns_name, &model, &session, call.thinking.as_ref())
            .await?;
        // この形を運べない経路は、ここで落とす。運べるかどうかは方言を知って
        // いる経路が答える (DR-0025) ので、core は provider の名前を知らないまま
        // 選別できる (DR-0014 §3)。全滅なら、断る理由は「そのモデルの経路が
        // 無い」ではなく「この形では運べない」— 別の受け口なら通るので、
        // 区別が付かないと直しようがない。
        routes.retain(|route| route.preset.wire().accepts(shape));
        // `stay` なら account 束縛の model の session を開始 account に留める
        // (DR-0035 §4)。開始 account が全部断れば、全経路が締め出された時と同じ
        // 429 になる。
        if let Some(start) = call.thinking.as_ref().and_then(ThinkingSession::stays_on) {
            routes.retain(|route| route.account() == start);
        }
        if routes.is_empty() {
            return Err(Error::UnsupportedRequestShape {
                model,
                shape: shape.as_str(),
            });
        }
        let now = now_unix();

        // 締め出している経路には、裏で様子を聞きに行く役を立てる。上限は
        // リセット時刻より早く開くこともあり、実リクエストを当てない限り
        // 開いたことに気づけない。聞き終わるのは待たない — この 1 本を
        // 遅くしてまで待つ価値は無く、結果は次のリクエストが使う。
        for route in &routes {
            if let Some(id) = &route.credential
                && let Some(probing) = route.preset.claim_probe(now)
            {
                self.probe_in_background(id, &route.preset, probing);
            }
        }

        // 上限を書いた経路の枠が読めていないなら、**判定の前に**聞いておく
        // (DR-0019 §6)。読めないままだとその経路は通らず、通らなければ応答
        // ヘッダも読めない (= 一度も貸せないまま閉じ続ける)。枠照会は
        // トークンを消費しないので、ここで待つ価値がある。低優先度の 1 本は
        // 上限に掛けない (DR-0036) ので、判定のために待つ理由も無い。
        if !call.low_priority {
            self.fill_quota_for_capped(&routes, now).await;
        }

        // 断られている経路は飛ばす。全滅なら router が 429 を組んで返す
        // (「候補が空」は経路を選ぶ側の判断、DR-0014 §8)。
        let (routes, skipped) = match self.router.select(
            &routes,
            &model,
            now,
            &call.origin(crate::stats::NO_CREDENTIAL),
            call.low_priority,
        ) {
            Selection::Ready { routes, skipped } => (routes, skipped),
            Selection::AllDenied { response, until } => {
                let missing = self.missing_routes(ns, &model).await;
                warn!(
                    model = %model,
                    routes = routes.len(),
                    %missing,
                    seconds = until - now,
                    "every route is denied; returning the time it reopens"
                );
                // 行き場を失った今が、状態を確かめる価値の最も高い瞬間。
                // 次の周期を待たずに聞きに行く。
                for route in &routes {
                    if let Some(id) = &route.credential
                        && let Some(probing) = route.preset.claim_ask(now)
                    {
                        self.probe_in_background(id, &route.preset, probing);
                    }
                }
                return Ok(Forwarded {
                    response,
                    credential: None,
                    route: "router".to_owned(),
                    model,
                    // 自前で組んだ断りなので、消費したトークンは無い。
                    usage: None,
                    pricing: None,
                    // 送っていないので、本文には触っていない。
                    cache_strategy: None,
                    origin: RequestOrigin::Unknown.as_str().to_owned(),
                    cache_ttl_secs: None,
                    // 送っていないので、閉じる本文も無い。
                    completion: None,
                });
            }
        };

        let mut attempts = Vec::new();
        // この経路に断られた応答のうち、最後のもの。全滅したときに返す。
        // 認証情報を添えて持ち回るのは、どの経路を通って返る応答でも同じ形
        // (応答 + 身元) にするため。使用量の集計に乗るのは 2xx だけで、断られた
        // 応答は集計されない (エラーの本文に usage は無い、DR-0011)。
        let mut denied: Option<(
            Response,
            Option<CredentialId>,
            String,
            Option<crate::provider::ClientError>,
        )> = None;
        // その断りを返した送信の番号 (一時ダンプの試行、DR-0038 決定 14)。
        let mut denied_attempt = 0;
        for route in &routes {
            match self.try_route(route, &call, &headers, &skipped).await {
                Err(Failure::Refuse(error)) => return Err(error),
                Ok(Attempt {
                    response: resp,
                    completion,
                }) => {
                    // 貼り付けるのは通った経路だけ。断られた先を覚えると、
                    // 次の転送も同じところから始めることになる。
                    if resp.status / 100 == 2 {
                        self.router.remember(ns, &session, &model, route).await;
                        if call.thinking.is_some() {
                            self.router
                                .remember_source(&session, agent.as_deref(), &model, route);
                        }
                        // 通ったなら締め出しの根拠は消えている。ただし低優先度で
                        // 通っても、通常の優先度の上限が開いた証拠にはならない
                        // (上限に当たった後も通るのが低優先度枠)。印は通常の
                        // 優先度の観測だけで付け外しする (DR-0036)。
                        if !call.low_priority {
                            route.preset.allow(&model);
                        }
                    }
                    // 採用した応答は upstream に届いた証拠なので、成功でなくても
                    // 到達できたこと自体は数える (DR-0021 §2)。数えないのは
                    // upstream 障害を疑う 5xx で、そちらは 529 と transport error
                    // だけを failing として別に記録する。credential や枠の断り
                    // (401 / 403 / 429) はこの分岐まで来ない。低優先度で透過した
                    // 429 / 529 は来る。429 は届いた証拠として数え、529 は failing
                    // にしない — 低優先度枠の混み具合で、上流の障害とは限らない
                    // (DR-0036)。
                    if resp.status < 500 {
                        self.status.observe_success(route.name()).await;
                    }
                    // ここまでで届いているのはヘッダだけ。本文がクライアント
                    // まで流れ切ったかどうかは crate::exchange が記録する。
                    exchange::record_upstream_headers(
                        &tracing::Span::current(),
                        &model,
                        route.name(),
                        resp.status,
                    );
                    // 本文 usage の読み方は、答えた provider だけが知っている
                    // (DR-0014 §4)。受け取り口は preset を知らないので、読む役を
                    // 応答と一緒に持たせて渡す。
                    let usage = usage_observer(route.preset.as_ref(), &resp);
                    let (origin, cache_strategy) = call.cache_view();
                    // 送る本文で `cache_control` が変わるのは戦略を書いた場合
                    // だけで、そこは戦略から寿命が決まる。読んで決めるのは
                    // 素通しのときだけなので、書き換え前の本文で同じ答えになる。
                    let cache_ttl_secs = cache::ttl_secs(cache_strategy, call.body);
                    // 返すのはこの経路で最後に送った 1 本 (送り直したならその方)。
                    if let Some(capture) = call.dump {
                        capture.adopt(call.sends.load(std::sync::atomic::Ordering::Acquire));
                    }
                    let pricing = route.preset.metering().pricing(&model);
                    return Ok(Forwarded {
                        response: resp,
                        credential: route.credential.clone(),
                        route: route.name().to_owned(),
                        model,
                        usage,
                        pricing,
                        cache_strategy,
                        origin: origin.as_str().to_owned(),
                        cache_ttl_secs,
                        completion,
                    });
                }
                Err(Failure::Switch(Switch {
                    reason,
                    denial,
                    client_error,
                })) => {
                    warn!(model = %model, route = route.name(), %reason, "switching routes");
                    attempts.push(UpstreamAttempt {
                        provider: route.name().to_owned(),
                        reason,
                    });
                    if let Some(resp) = denial {
                        if resp.status == 529 {
                            self.status
                                .observe_failure(route.name(), "upstream_http", Some(529))
                                .await;
                        }
                        let (resp, body) = match egress::buffer(resp).await {
                            Ok(buffered) => buffered,
                            Err(error) => {
                                warn!(route = route.name(), %error, "cannot read the refused response body");
                                continue;
                            }
                        };
                        // 時間が経てば空く断りなら、次のリクエストで同じ壁に
                        // 当たらないよう期限を控える。読み方は provider が持つ。
                        let now = now_unix();
                        if let Some(denial) = route.preset.reject(
                            resp.status,
                            &resp.headers,
                            Some(&body),
                            &model,
                            now,
                        ) {
                            // 組織ごとの断りは upstream の異常ではないので、
                            // 警告では出さない。1 時間に 1 度、締め出しを
                            // 付け直したときだけ状況を知らせる。
                            if denial.reason == crate::denial::Reason::OrgNotAllowed {
                                info!(
                                    route = route.name(),
                                    seconds = denial.until - now,
                                    hint = ORG_NOT_ALLOWED_HINT,
                                    "the upstream refuses OAuth use for this organization; holding this route"
                                );
                                // 断りの応答は理由を持たないので、答えられる
                                // 経路なら別の口に聞いて一覧に添える。締め出し
                                // 1 回につき 1 度だけ聞く。
                                if let Some(id) = &route.credential
                                    && route.preset.claim_standing_check(denial.until, now)
                                {
                                    self.check_standing_in_background(
                                        id,
                                        &route.preset,
                                        denial.until,
                                    );
                                }
                            } else {
                                warn!(
                                    route = route.name(),
                                    status = resp.status,
                                    reason = ?denial.reason,
                                    seconds = denial.until - now,
                                    "excluding this route from candidates"
                                );
                            }

                            // 断られたのに理由が応答に無いなら、枠を聞きに行く。
                            // 当て推量の 60 秒を、どの枠がいつ開くかという
                            // 実際の答えに差し替えられる (DR-0007)。
                            if denial.reason == crate::denial::Reason::Busy
                                && let Some(id) = &route.credential
                                && let Some(probing) = route.preset.claim_ask(now)
                            {
                                self.probe_in_background(id, &route.preset, probing);
                            }
                        }
                        denied = Some((
                            resp,
                            route.credential.clone(),
                            route.name().to_owned(),
                            client_error.map(|error| *error),
                        ));
                        denied_attempt = call.sends.load(std::sync::atomic::Ordering::Acquire);
                    }
                }
            }
        }

        // 断られた応答を見ていたなら、最後のものをそのまま返す。こちらで
        // 別の状態に置き換えると、`retry-after` のようなクライアントが次の
        // 一手を決める手掛かりまで消える。
        if let Some((resp, credential, route, client_error)) = denied {
            let resp = match client_error {
                Some(error) => client_error_response(resp, error)?,
                None => resp,
            };
            let missing = self.missing_routes(ns, &model).await;
            warn!(
                model = %model,
                status = resp.status,
                routes = routes.len(),
                %missing,
                "exhausted all routes; returning the last denial as-is"
            );
            if let Some(capture) = call.dump {
                capture.adopt(denied_attempt);
            }
            return Ok(Forwarded {
                response: resp,
                credential,
                route,
                model,
                // 断られた応答に usage は載らない (DR-0011)。
                usage: None,
                pricing: None,
                cache_strategy: None,
                origin: RequestOrigin::Unknown.as_str().to_owned(),
                cache_ttl_secs: None,
                // 断りの本文に会話の終わりは載らない。
                completion: None,
            });
        }

        Err(Error::AllUpstreamsFailed { model, attempts })
    }

    /// 全滅のログに添える、振り分け規則に書いてあるのに一覧に載っていない経路。
    ///
    /// 一覧から外れる典型は credential の更新が断られた経路 (一覧を取れない
    /// まま再起動すると空になる) なので、記録されている認証の状態を添える。
    /// 全滅したときだけ組む — 通るリクエストのたびに一覧を引き直す必要は無い。
    async fn missing_routes(&self, ns: &NamespaceView, model: &str) -> String {
        let mut described = Vec::new();
        for (name, credential) in self.router.missing_from_catalog(ns, model).await {
            let auth = match &credential {
                Some(id) => self
                    .credentials
                    .auth_state(id)
                    .await
                    .map(|auth| auth.status),
                None => None,
            };
            described.push((name, auth));
        }
        crate::router::describe_missing(&described)
    }

    /// 1 経路を試す。切り替える価値のある失敗なら理由を返す。
    ///
    /// [`Failure::Switch`] は「次を試してよい」という意味で、呼び出し側へ
    /// そのまま返すべきエラーではない。切り替えても直らない失敗のうち、
    /// upstream が断ったもの (リクエストが不正) は `Ok` の応答として返し、
    /// 送る前に本文を変換できなかったものは [`Failure::Refuse`] で返す。
    async fn try_route(
        &self,
        route: &Arc<Route>,
        call: &Call<'_>,
        headers: &[(String, String)],
        skipped: &[events::Skipped],
    ) -> std::result::Result<Attempt, Failure> {
        let credential = match &route.credential {
            Some(id) => match self.credentials.acquire(id).await {
                Ok(c) => Some(c),
                // 認証情報を用意できないなら、この経路は使えない。
                // 他の経路は別の認証情報を使うので、試す価値がある。
                Err(e) => return Err(Switch::to_next(e.to_string()).into()),
            },
            None => None,
        };

        // upstream の既定に、この認証情報で拒否されたと分かっている分を足す。
        // 同じ upstream でも region や契約で受け付ける beta が違うので、
        // 学習結果は認証情報ごとに持つ (DR-0003)。
        let learned: Vec<String> = credential
            .as_ref()
            .map(|c| c.denied_beta.iter().cloned().collect())
            .unwrap_or_default();
        let negotiation = route.preset.negotiation();

        let mut sending = Headers::new(headers.to_vec());
        let prepared = negotiation
            .map(|n| n.prepare(&mut sending, &learned))
            .unwrap_or_default();
        let negotiated = negotiated_rewrites(call, headers, &sending, &prepared, &[]);
        let sent = prepared.sent;

        let sent_response = self
            .send(
                route,
                call,
                credential.as_ref(),
                sending,
                negotiated,
                skipped,
            )
            .await?;
        let completion = sent_response.completion;
        let resp = self
            .admit(route, call.model, sent_response.response)
            .await?;

        // 交渉するものを載せていないなら、失敗の原因は他にある。
        if resp.status != 400 || sent.is_empty() {
            return Ok(Attempt::of(resp, completion, call.low_priority)?);
        }
        let Some(negotiation) = negotiation else {
            return Ok(Attempt::of(resp, completion, call.low_priority)?);
        };

        let (resp, raw) = egress::buffer(resp)
            .await
            .map_err(|e| Switch::to_next(e.to_string()))?;
        let raw = String::from_utf8_lossy(&raw);
        let Some(blamed) = negotiation.blame(&raw, &sent) else {
            return Ok(Attempt::of(resp, completion, call.low_priority)?);
        };

        warn!(
            route = route.name(),
            flags = ?blamed,
            "the sent header was rejected; dropping it and retrying"
        );
        if let Some(id) = &route.credential
            && let Err(e) = self.credentials.record_denied_beta(id, &blamed).await
        {
            // 覚えられなくても転送は続ける。次も同じ失敗を 1 回踏むだけで、
            // ここで諦めるとクライアントには何も返らない。
            warn!(credential = %id, %e, "cannot save the denied flag");
        }

        let mut retrying = Headers::new(headers.to_vec());
        let mut learned = learned;
        learned.extend(blamed.iter().cloned());
        let prepared = negotiation.prepare(&mut retrying, &learned);
        let negotiated = negotiated_rewrites(call, headers, &retrying, &prepared, &blamed);

        // 送り直すのは 1 回だけ。これでも失敗ならクライアントへ返す。
        let sent_response = self
            .send(
                route,
                call,
                credential.as_ref(),
                retrying,
                negotiated,
                skipped,
            )
            .await?;
        let resp = self
            .admit(route, call.model, sent_response.response)
            .await?;
        Ok(Attempt::of(
            resp,
            sent_response.completion,
            call.low_priority,
        )?)
    }

    async fn admit(
        &self,
        route: &Arc<Route>,
        model: &str,
        sent: SentResponse,
    ) -> std::result::Result<Response, Switch> {
        // 落とした欄は送った直後 ([`Self::send`]) に読み終えている。仕上げには要らない。
        let SentResponse { response, mode, .. } = sent;
        match route
            .preset
            .admit(response, model, now_unix())
            .await
            .map_err(|e| Switch::to_next(e.to_string()))?
        {
            Admission::Admitted(response) => egress::finish_response(SentResponse {
                response,
                mode,
                dropped: Vec::new(),
            })
            .await
            .map_err(|e| Switch::to_next(e.to_string())),
            Admission::Rejected {
                response,
                reason,
                denial,
                client_error,
            } => {
                if denial
                    .as_ref()
                    .is_some_and(|denial| denial.reason == crate::denial::Reason::Busy)
                {
                    self.status
                        .observe_failure(route.name(), "busy", None)
                        .await;
                }
                let response = egress::finish_response(SentResponse {
                    response,
                    mode,
                    dropped: Vec::new(),
                })
                .await
                .map_err(|e| Switch::to_next(e.to_string()))?;
                Err(Switch {
                    reason,
                    denial: Some(response),
                    client_error: client_error.map(Box::new),
                })
            }
        }
    }

    /// この系列で送り直し続ける上限 (DR-0024 §3)。
    ///
    /// 比率で書かれた上限は、そのモデルの単価から起こす。1 時間 write か
    /// cache read の単価を持たないモデルでは既定へ落ちる — 推測した分岐時間で
    /// 送り直し続けるより、
    /// 決め打ちの長さのほうが読める (設定を書いた時点で警告している)。
    fn horizon_for(&self, call: &Call<'_>, route: &Route) -> std::time::Duration {
        call.cache
            .and_then(|rule| rule.keepalive_horizon)
            .and_then(|horizon| {
                let pricing = route.preset.metering().pricing(call.model);
                horizon.resolve(pricing.as_ref())
            })
            .unwrap_or(crate::config::DEFAULT_KEEPALIVE_HORIZON)
    }

    /// このモデルの損益分岐時間 (DR-0024 §3)。1 時間 write か cache read の
    /// 単価が分からなければ `None`。
    ///
    /// 設定の期間が比率で書かれているかに依らず出す — 見る側が知りたいのは
    /// 「今の継ぎ足しが分岐点の手前か先か」で、書き方は関係ない。
    fn breakeven_for(&self, call: &Call<'_>, route: &Route) -> Option<std::time::Duration> {
        let pricing = route.preset.metering().pricing(call.model);
        crate::config::KeepaliveHorizon::breakeven(pricing.as_ref())
    }

    /// この 1 本を控える (= 送り直しの対象にする) 条件を満たすか。
    ///
    /// 連鎖の見立てを知らせに出す側と、実際に控える側で同じ判定を使う。
    /// 片方だけが真になると、繋ぐ気の無い系列に「この先どこまで繋ぐ」と
    /// 言うか、言わずに繋ぐことになる。
    ///
    /// cache に乗ったかどうかはここでは分からない (応答を読み切るまで出ない)
    /// ので、入っていない — 乗らなかった 1 本は約束を取り消して畳む
    /// (DR-0027 決定 8)。
    fn will_keep(&self, call: &Call<'_>) -> bool {
        call.series.is_some() && keepalive::carries_tools(call.body)
    }

    /// この 1 本の系列 (控えの鍵)。名乗りか prefix が無ければ `None`。
    fn series_of(&self, call: &Call<'_>) -> Option<keepalive::Series> {
        call.series.as_ref().map(|series| keepalive::Series {
            session_id: series.session_id.clone(),
            prefix: series.prefix.clone(),
        })
    }

    /// 届いた 1 本を、そのまま送り直せる形で控える支度をする (DR-0027 決定 1・8)。
    ///
    /// 控えを置くのは応答の usage を読み終えた後なので、ここで作るのは
    /// **その時に置く控え**と、それを受け取る役 ([`Keeping`]) だけ。cache に
    /// 乗らなかった 1 本を控えないための判断材料 (`cache`) は、応答を読み切る
    /// までどこにも無い。
    ///
    /// 道具を渡していないリクエスト (分類器・要約など) は控えない。本流とは
    /// 別のプレフィックスで走るので、そこを撫でても延ばしたい cache は延びない
    /// (DR-0024 §2 の横断条件をそのまま引き継ぐ)。
    fn keep_alive(
        &self,
        call: &Call<'_>,
        route: &Route,
        body: Value,
        headers: Vec<(String, String)>,
        sent_at_ms: i64,
        cache_notice: Option<String>,
    ) -> Option<Arc<dyn exchange::CacheWitness>> {
        if !self.will_keep(call) {
            return None;
        }
        let series = self.series_of(call)?;
        let sent = keepalive::Sent {
            series,
            ns: call.ns.to_owned(),
            model: call.model.to_owned(),
            route: route.name().to_owned(),
            body,
            // 認証は控えない。送り直すときに経路が付け直すので、持っていると
            // 期限の切れた token を持ち回ることになる。
            headers: headers
                .into_iter()
                .filter(|(name, _)| !is_authorization(name))
                .collect(),
            path: call.path.to_owned(),
            query: call.query.map(str::to_owned),
            shape: call.shape,
            sent_at_ms,
            horizon: self.horizon_for(call, route),
            cache_notice,
        };
        Some(Arc::new(Keeping {
            keepalive: Arc::clone(&self.keepalive),
            sent: Mutex::new(Some(sent)),
        }) as Arc<dyn exchange::CacheWitness>)
    }

    /// 控えた 1 本を送り直す (DR-0027)。
    ///
    /// 経路は名前で引き直す。控えた時点の `Arc<Route>` を持ち回ると、締め出しも
    /// 候補の入れ替わりも見ないまま古い経路へ出し続けることになる。
    async fn send_keepalive(&self, kept: &keepalive::Kept) -> keepalive::Outcome {
        let Some(ns) = self.router.namespace(&kept.ns) else {
            warn!(ns = %kept.ns, "the namespace this conversation used is gone; not replaying");
            return keepalive::Outcome::Unsent;
        };
        let body = keepalive::body_to_send(kept);
        let session = session::derive(&body, &kept.headers);
        let routes = match self
            .router
            .routes_for(&ns, &kept.ns, &kept.model, &session)
            .await
        {
            Ok(routes) => routes,
            Err(e) => {
                warn!(model = %kept.model, %e, "cannot pick a route to replay on");
                return keepalive::Outcome::Unsent;
            }
        };
        let Some(route) = routes.iter().find(|route| route.name() == kept.route) else {
            warn!(route = %kept.route, "the route this conversation was cached on is gone; not replaying");
            return keepalive::Outcome::Unsent;
        };
        let credential = match &route.credential {
            Some(id) => match self.credentials.acquire(id).await {
                Ok(c) => Some(c),
                Err(e) => {
                    warn!(credential = %id, %e, "cannot use this credential to replay");
                    return keepalive::Outcome::Unsent;
                }
            },
            None => None,
        };

        let mut body = body;
        if let Some(upstream) = &route.upstream_model {
            egress::rewrite_model(&mut body, upstream);
        }
        let learned: Vec<String> = credential
            .as_ref()
            .map(|c| c.denied_beta.iter().cloned().collect())
            .unwrap_or_default();
        let mut headers = Headers::new(kept.headers.clone());
        if let Some(negotiation) = route.preset.negotiation() {
            negotiation.prepare(&mut headers, &learned);
        }

        let sent_at_ms = now_unix_ms();
        let sent = match egress::send(
            &self.http,
            route.preset.as_ref(),
            credential.as_ref(),
            EgressRequest {
                path: kept.path.clone(),
                query: kept.query.clone(),
                body,
                headers,
                shape: kept.shape,
            },
            None,
        )
        .await
        {
            Ok(sent) => sent,
            Err(error) => {
                warn!(route = route.name(), %error, "the replay could not be sent");
                return keepalive::Outcome::Unsent;
            }
        };
        let status = sent.response.status;
        let usage = usage_observer(route.preset.as_ref(), &sent.response);
        // 応答は読み捨てる。読むのは usage だけ — 繋がったのか書き直したのかは
        // そこにしか出ない。
        let outcome = match egress::buffer(sent.response).await {
            Ok((_, raw)) => usage.map(|mut observer| {
                observer.observe(&raw);
                Box::new(observer).finish()
            }),
            Err(error) => {
                warn!(route = route.name(), %error, "the replayed response could not be read");
                None
            }
        };
        let usage = outcome.and_then(|outcome| outcome.usage);
        // 自送信も普通の 1 本として数える (DR-0027 決定 6)。日別の発火回数も
        // 費用も、素性で割れば集計から自然に取れる。
        if let Some(usage) = &usage {
            self.stats.record(
                to_unix_secs(sent_at_ms),
                route.credential.as_ref().map(CredentialId::as_str),
                &kept.model,
                RequestOrigin::Keepalive.as_str(),
                usage,
                route.preset.metering().pricing(&kept.model).as_ref(),
            );
        }
        let cache = events::Cache::of(usage.as_ref());
        let evidence = keepalive::Evidence {
            cache,
            status,
            usage,
        };
        // 断られた送り直しは cache を延ばしていないので、寿命を約束しない (DR-0012)。
        let promised = status / 100 == 2;
        self.events.publish(events::Event::new(
            sent_at_ms,
            &events::Origin {
                principal: None,
                session_id: Some(&kept.session_id),
                // gateway 自身の送り直しで、どの agent も出していない。
                agent_id: None,
                prefix: Some(&kept.prefix),
                ns: &kept.ns,
                model: &kept.model,
                credential: route.name(),
                origin: RequestOrigin::Keepalive.as_str(),
                cache_ttl_secs: cache::ttl_secs(Some(CacheStrategy::Keepalive), &kept.body)
                    .filter(|_| promised),
                cache_notice: kept.cache_notice.as_deref().filter(|_| promised),
                chain: None,
                breakeven: None,
            },
            status,
        ));
        if status / 100 != 2 {
            warn!(
                route = route.name(),
                status, "the replay was refused; trying again on the next turn"
            );
            return keepalive::Outcome::Unsent;
        }
        info!(
            session = %kept.session_id,
            prefix = %kept.prefix,
            model = %kept.model,
            route = route.name(),
            cache = cache.as_str(),
            "replayed the last request to keep the cache alive"
        );
        keepalive::Outcome::Sent(evidence)
    }

    async fn send(
        &self,
        route: &Arc<Route>,
        call: &Call<'_>,
        credential: Option<&Credential>,
        headers: Headers,
        negotiated: serde_json::Map<String, Value>,
        skipped: &[events::Skipped],
    ) -> std::result::Result<Sent, Failure> {
        // upstream での名前がクライアントの名前と違う経路にだけ、書き換えて
        // 送る。何という名前で受け付けるかは discovery が答えている。
        let mut body = call.body.clone();
        if let Some(upstream) = &route.upstream_model {
            egress::rewrite_model(&mut body, upstream);
        }
        // prompt cache の扱いは経路ごとに決める (DR-0024)。見るのは解決後の
        // モデル名と呼び出し元で、どちらもこの 1 本の間は変わらない。
        let (origin, strategy) = call.cache_view();
        // 跨いだ session の thinking は text にする (DR-0035 §5)。
        // cache 戦略より前に当てる — 整える `cache_control` は変換後の本文の上に
        // 置く。控え (keepalive) も変換後の本文を持つ。
        let crossing = call.crossing(route);
        if crossing == Crossing::ThinkingAsText {
            crate::thinking::as_text(&mut body);
        }
        // この 1 本の時刻は**ここで 1 回だけ**読む。知らせの `ts` にも、
        // 連鎖の起点にも同じ値を使う。
        let sent_at_ms = now_unix_ms();
        let mut chain = None;
        if let Some(strategy) = strategy {
            cache::apply(&mut body, strategy);
            if strategy == CacheStrategy::Keepalive && self.will_keep(call) {
                // 控えを置くのは応答を見た後だが、見立てはこの時点で全部
                // 決まる — 実リクエストは連鎖を 0 から数え直すので、起点は
                // この 1 本の時刻、終わりは期間から出る (DR-0012)。乗らな
                // かったときは `cache_expired` が取り消す (決定 8)。
                chain = Some(keepalive::Chain::promised(
                    sent_at_ms,
                    self.horizon_for(call, route),
                ));
            }
        }
        // 分岐点は連鎖の起点から数える。単価を持たないモデルでは出せない。
        let breakeven = chain
            .zip(self.breakeven_for(call, route))
            .map(|(chain, breakeven)| keepalive::Breakeven::from(chain.since_ms, breakeven));
        // 送る本文が決まったので、この 1 本が残す cache の寿命も決まる。
        let cache_ttl_secs = cache::ttl_secs(strategy, &body);
        // 寿命を約束する 1 本には名前を付ける (DR-0012)。見張っている系列なら
        // その名前を覚えるので、果たせずに終わったときに名指しで取り消せる。
        // 約束は控えに載って再起動を跨ぐ。名前を付けるのはここで、覚えるのは
        // 控えを置くとき。
        let cache_notice = cache_ttl_secs.map(|_| self.keepalive.promise());
        // 送り直しに備えて、線に乗る形のまま控えておく (DR-0027 決定 1)。
        // 応答を見てから置くので、ここでは写しを持つだけ。
        let keeping = (strategy == Some(CacheStrategy::Keepalive))
            .then(|| (body.clone(), headers.as_slice().to_vec()));

        let attempt = call.sends.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        // 一時ダンプ (DR-0038) へは、この経路へ送る形を決めるまでの書き換えを
        // 試行ごとに添える (別名の解決と cache の付け替えは経路ごとに効く)。
        let teeing = call.dump.map(|capture| {
            let connected_at = capture.connect(attempt, route.name());
            let credential = route.credential.as_ref().map(CredentialId::as_str);
            let mut rewrites = serde_json::Map::new();
            rewrites.insert(
                "model".to_owned(),
                Value::from(route.upstream_model.as_deref().unwrap_or(call.model)),
            );
            if crossing == Crossing::ThinkingAsText {
                rewrites.insert("thinking_as_text".to_owned(), Value::Bool(true));
            }
            if let Some(strategy) = strategy {
                rewrites.insert("cache_strategy".to_owned(), Value::from(strategy.as_str()));
            }
            if let Some(ttl) = cache_ttl_secs {
                rewrites.insert("cache_ttl_secs".to_owned(), Value::from(ttl));
            }
            rewrites.extend(negotiated);
            move |status: u16, headers: &Headers, body: egress::BodyStream| {
                capture.tee(
                    crate::dump::Upstream {
                        attempt,
                        route: route.name(),
                        credential,
                        status,
                        headers,
                        connected_at,
                        rewrites: rewrites.clone(),
                    },
                    body,
                )
            }
        });
        let resp = match egress::send(
            &self.http,
            route.preset.as_ref(),
            credential,
            EgressRequest {
                path: call.path.to_owned(),
                query: call.query.map(str::to_owned),
                body,
                headers,
                shape: call.shape,
            },
            teeing.as_ref().map(|tee| {
                tee as &(
                     dyn Fn(u16, &Headers, egress::BodyStream) -> egress::BodyStream + Send + Sync
                 )
            }),
        )
        .await
        {
            Ok(response) => response,
            // 本文を変換できないなら、どの経路へ送っても同じ結果になる。
            // 経路の不調ではないので、数えずにそのまま返す。
            Err(error @ Error::UntranslatableRequest(_)) => return Err(Failure::Refuse(error)),
            Err(error) => {
                self.status
                    .observe_failure(route.name(), "transport", None)
                    .await;
                return Err(Switch::to_next(error.to_string()).into());
            }
        };

        // 経路が上流へ渡せなかった欄を、どの会話・どの agent の 1 本かと一緒に
        // 残す。落としたのは方言の都合で、知っているのは Wire だが、素性を
        // 知っているのはここ (DR-0014 の境界)。
        // 落とした欄のうち server review を頼む欄だけは名指しする。落とした 1 本の
        // 影響がその 1 本で終わらない ([`session::SERVER_REVIEW_FIELD`])。
        // 結果を作って返すことはしない — 作れば安全判定の偽装になる。
        let safeguards_dropped = resp
            .dropped
            .iter()
            .any(|field| field == session::SERVER_REVIEW_FIELD);
        if safeguards_dropped {
            warn!(
                model = %call.model,
                route = route.name(),
                session = call.session_id.as_deref().unwrap_or("-"),
                agent = call.agent_id.unwrap_or("-"),
                dropped = ?resp.dropped,
                "dropping `safeguards`: this route cannot carry auto mode server review, \
                 and the client may stop asking for it until it restarts"
            );
        } else if !resp.dropped.is_empty() {
            warn!(
                model = %call.model,
                route = route.name(),
                session = call.session_id.as_deref().unwrap_or("-"),
                agent = call.agent_id.unwrap_or("-"),
                dropped = ?resp.dropped,
                "dropping request fields this route cannot carry upstream"
            );
        }

        // 便乗して枠を拾う (DR-0007)。読むのはヘッダだけなので、本文はこの後も
        // そのまま流れる。上限に当たった応答こそ見たいので、status では絞らない。
        let now_ms = now_unix_ms();
        if let Some(id) = &route.credential
            && let Some(snapshot) = route.preset.observe_quota(&resp.response.headers, now_ms)
        {
            self.observe_usage(id, snapshot).await;
        }

        // 届いた 1 本だけを控える。断られた応答の経路を控えると、送り直しは
        // その塞がった先へ行くことになる。置くのは応答を読み切った後なので、
        // ここでは控えを持った役を作るだけ (DR-0027 決定 8)。
        let keeping = keeping
            .filter(|_| resp.response.status / 100 == 2)
            .and_then(|(body, headers)| {
                self.keep_alive(call, route, body, headers, sent_at_ms, cache_notice.clone())
            });

        // 見ている人へ知らせる (DR-0012)。prompt cache の起点に合わせて、
        // この試行を upstream へ送り始めた時刻を流す。断られた応答も流すので、
        // status で絞らない。ただし断られた 1 本には延ばす cache が無いので、
        // 寿命は約束しない (控えを置かないのと対称、DR-0027 決定 8)。
        let promised = resp.response.status / 100 == 2;
        let mut event = events::Event::with_skipped(
            sent_at_ms,
            &events::Origin {
                origin: origin.as_str(),
                cache_ttl_secs: cache_ttl_secs.filter(|_| promised),
                cache_notice: cache_notice.as_deref().filter(|_| promised),
                chain: chain.filter(|_| promised),
                breakeven: breakeven.filter(|_| promised),
                ..call.origin(route.name())
            },
            resp.response.status,
            skipped.to_vec(),
        );
        event.thinking_as_text = crossing == Crossing::ThinkingAsText;
        event.thinking_dropped_by_switch = crossing == Crossing::ThinkingDropped;
        event.safeguards_dropped = safeguards_dropped;
        event.low_priority = call.low_priority;
        self.events.publish(event);
        // 応答が閉じたときの知らせは、素性がここで揃う。終わり方が分かるのは
        // 本文を流し切ったところ ([`crate::exchange`]) なので、下書きだけを
        // 作って持たせる。会話でない口 (`count_tokens`) には作らない。
        let completion = is_conversation(call.path).then(|| exchange::Completion {
            events: Arc::clone(&self.events),
            notice: events::Response::pending(
                sent_at_ms,
                &events::Origin {
                    origin: origin.as_str(),
                    ..call.origin(route.name())
                },
                resp.response.status,
            ),
            // cache の結果を待っている役。控えを置くかどうかは、そこでしか
            // 決まらない (DR-0027 決定 8)。
            cache: keeping,
        });
        Ok(Sent {
            response: resp,
            completion,
        })
    }

    /// 控えを読み戻して、送り直しの予定を張り直す (DR-0027)。
    ///
    /// 送る役として自分を渡す。控えは弱い参照で持つので、輪にはならない。
    pub fn start_keepalive(self: &Arc<Self>) {
        self.keepalive
            .served_by(Arc::downgrade(self) as std::sync::Weak<dyn keepalive::Sender>);
        self.keepalive.restore();
    }

    /// この会話への cache keepalive を止める (DR-0024 §2 の pause API)。
    ///
    /// 控えを落とすだけ。置き場は兄弟と共有しているので、落とした時点で
    /// 相手からも消える (DR-0027 決定 3) — 兄弟へ渡す経路は要らない。
    /// 解除は、その会話から実リクエストが 1 本来たとき自動で起きる。
    pub fn pause_keepalive(&self, session_id: &str) {
        info!(session = session_id, "pausing the cache keepalive");
        self.keepalive.pause(session_id);
    }

    /// この会話の cache / keepalive の状態 (DR-0042 決定 1)。
    ///
    /// 控えと経路の印を写すだけで、期限や経路の判定はしない。控えの無い会話は
    /// `series` が空。
    pub async fn session(&self, session_id: &str) -> sessions::SessionReport {
        let series = self
            .series_reports(self.keepalive.kept_of(session_id).await)
            .await
            .into_iter()
            .map(|(_, series)| series)
            .collect();
        sessions::SessionReport::new(session_id.to_owned(), series)
    }

    /// 控えのある会話の一覧 (DR-0042 決定 2)。`ns` を渡すと、その面を通った
    /// 系列だけを残し、系列を持たなくなった会話は落とす。
    pub async fn sessions(&self, ns: Option<&str>) -> sessions::SessionsReport {
        let mut by_session: std::collections::BTreeMap<String, Vec<sessions::SeriesReport>> =
            std::collections::BTreeMap::new();
        for (session_id, series) in self.series_reports(self.keepalive.kept_all(ns).await).await {
            by_session.entry(session_id).or_default().push(series);
        }
        sessions::SessionsReport::new(
            by_session
                .into_iter()
                .map(|(session_id, series)| sessions::SessionReport::new(session_id, series)),
        )
    }

    /// 控えを、会話の id と系列の答えの組にする。
    ///
    /// 系列が試す経路は面とモデルで決まるので、同じ組は 1 回だけ引く。
    async fn series_reports(
        &self,
        kept: Vec<keepalive::KeptMeta>,
    ) -> Vec<(String, sessions::SeriesReport)> {
        let mut routes_by: HashMap<(String, String), Vec<sessions::RouteReport>> = HashMap::new();
        let mut reports = Vec::with_capacity(kept.len());
        for kept in kept {
            let key = (kept.ns.clone(), kept.model.clone());
            let routes = match routes_by.get(&key) {
                Some(routes) => routes.clone(),
                None => {
                    let routes = self.series_routes(&kept.ns, &kept.model).await;
                    routes_by.insert(key, routes.clone());
                    routes
                }
            };
            let session_id = kept.session_id.clone();
            reports.push((session_id, sessions::SeriesReport::new(kept, routes)));
        }
        reports
    }

    /// この面とモデルで試される経路を試す順に並べ、経路ごとに認証情報の名前と
    /// このモデルに効く上限の印を添える (DR-0042 決定 1 の `routes`)。
    ///
    /// 面が設定から消えていれば空。経路の名前と印は同じ設定の世代から引く。
    /// 印は期限が過ぎていても写す — 判定は読む側が壁時計で行う (DR-0042 決定 1)。
    async fn series_routes(&self, ns_name: &str, model: &str) -> Vec<sessions::RouteReport> {
        let Some(ns) = self.namespace(ns_name) else {
            return Vec::new();
        };
        let names = self.router.route_names(&ns, model).await;
        let active = ns.active();
        names
            .into_iter()
            .map(|name| sessions::RouteReport {
                credential: active
                    .config()
                    .routes
                    .get(&name)
                    .and_then(|route| route.credential.clone()),
                limited: active
                    .preset(&name)
                    .and_then(|preset| preset.limited(model))
                    // 印は秒で持ち、答えに載る時刻はミリ秒 (usage の `denials` と同じ)。
                    .map(|until| sessions::Limited {
                        until: crate::credential::time::to_unix_ms(until),
                    }),
                route: name,
            })
            .collect()
    }

    /// ns 認証 `jwt` の自動の鍵の入れ替えを始める (DR-0037 §3)。最初の 1 回は
    /// すぐ走り、全 ns を確かめる。
    pub fn start_key_rotation(&self) {
        tokio::spawn(crate::key_rotation::run(
            Arc::clone(&self.router),
            Arc::clone(&self.key_rotation),
        ));
    }

    /// upstream service 状態の収集を開始する。
    pub fn start_status(&self) {
        self.status.start();
    }

    /// upstream service 状態を返す。refresh 時だけ取得完了を待つ。
    pub async fn status_report(&self, refresh: bool) -> crate::status::Report {
        if refresh {
            self.status.refresh_all().await;
        }
        self.status.report().await
    }

    /// 経路ごとの利用状況。
    ///
    /// `probe` が真なら、先に能動プローブを投げてから作る。既定を便乗のみに
    /// するのは、usage の確認が usage を勝手に消費する構図を避けるため
    /// (DR-0007)。
    pub async fn usage_report(&self, probe: bool) -> quota::Report {
        let probed = if probe {
            self.probe_usage().await
        } else {
            None
        };

        // 報告に載る時刻は Unix ミリ秒 (DR-0012)。締め出しの印だけは秒で持つ。
        let now_ms = now_unix_ms();
        let now_secs = crate::credential::time::to_unix_secs(now_ms);
        let active = self.router.active();
        let config = active.config();
        let mut credentials = Vec::new();
        for (name, route) in &config.routes {
            // 今の観測も、観測が無いときに何と言えるかも、持っているのは経路
            // (DR-0014 §3)。置き場はディスクとの出入りだけを担う。
            let preset = active.preset(name);
            let mut snapshot = preset.and_then(|preset| preset.quota());
            if let Some(snapshot) = snapshot.as_mut() {
                mark_expired_windows(snapshot, now_ms);
            }
            let support = preset.map_or(
                // 経路を組めなかった名前について、こちらから言えることは無い。
                quota::Support::UpstreamDependent,
                |preset| preset.quota_support(),
            );
            let credential = route.credential(config);
            let credential_type =
                credential.map_or("none", crate::config::CredentialSpec::type_name);

            let mut entry = quota::CredentialUsage::new(name, credential_type, support, snapshot);
            if let Some(id) = credential.and(route.credential.as_ref()) {
                entry.auth = self.credentials.auth_state(&CredentialId::new(id)).await;
                add_login_path(
                    &mut entry.auth,
                    credential.is_some_and(crate::config::CredentialSpec::supports_web_login),
                    id,
                );
            }
            entry.denials = preset
                .into_iter()
                .flat_map(|preset| preset.denials(now_secs))
                .map(|denial| quota::CredentialDenial {
                    reason: denial.reason,
                    until: crate::credential::time::to_unix_ms(denial.until),
                    model: match denial.scope {
                        crate::denial::Scope::Everything => None,
                        crate::denial::Scope::Model(model)
                        | crate::denial::Scope::Models(model) => Some(model),
                    },
                })
                .collect();
            // 組織ごと断られているのは「ログインは生きている」状態なので、
            // refresh の結果より新しい観測になる。断りの応答は理由を持たない
            // ので、別の口に聞けた状態があればそれを、無ければ推定を hint へ
            // 回す。再ログインでは直らないので `login_path` は付けない。
            if let Some(preset) = preset
                && preset.org_not_allowed(now_secs).is_some()
            {
                let standing = preset.standing_of_org(now_secs).unwrap_or_default();
                entry.auth = Some(quota::AuthState {
                    status: quota::AuthStatus::OrgNotAllowed,
                    reason: Some(
                        "the login still works, but the upstream refuses OAuth use for this organization"
                            .to_owned(),
                    ),
                    subscription_status: standing.subscription_status,
                    hint: Some(
                        standing
                            .hint
                            .unwrap_or_else(|| ORG_NOT_ALLOWED_HINT.to_owned()),
                    ),
                    login_path: None,
                    observed_at: now_ms,
                });
            }
            entry.limits = probed
                .as_ref()
                .and_then(|p| p.limits.get(name.as_str()).cloned());
            entry.probe_error = probed
                .as_ref()
                .and_then(|p| p.errors.get(name.as_str()).cloned());
            credentials.push(entry);
        }

        let mut report = quota::Report::new(now_ms, credentials);
        report.probe = probed.map(|p| p.spent);
        report
    }

    /// 枠を聞ける経路に、最小のリクエストを 1 本ずつ投げる。
    ///
    /// 失敗した credential はその理由を控えて先へ進む。1 つの認証切れで
    /// 一覧全体が返らなくなると、確認したかった他の credential まで見えない。
    async fn probe_usage(&self) -> Option<Probed> {
        let mut spent = quota::Probe::default();
        let mut errors = std::collections::BTreeMap::new();
        let mut limits = std::collections::BTreeMap::new();

        let active = self.router.active();
        for (name, preset) in active.presets() {
            if preset.quota_api().is_none() {
                continue;
            }
            // 組織ごと断られている間は聞いても断られる。空くのは cooldown が
            // 明けて実リクエストが 1 本通ったときなので、ここでは黙って飛ばす。
            if preset.org_not_allowed(now_unix()).is_some() {
                continue;
            }
            let Some(credential_name) = active
                .config()
                .routes
                .get(name)
                .and_then(|route| route.credential.as_deref())
            else {
                continue;
            };
            let id = CredentialId::new(credential_name);
            // 枠を聞くのが先。こちらはトークンを使わないので、この後の
            // 最小リクエストが失敗しても、枠だけは見えるようにしておく。
            if let Some(found) = self.ask_limits(&id, preset).await {
                // 一覧に載せるだけでなく経路の印にも引き直す。ヘッダで観測できる
                // まで何も知らない経路 (codex は実リクエストが通るまで窓を持たない)
                // が、聞けた答えで spend_down (DR-0018) を判定できるようになる。
                preset.apply_quota(&found, now_unix());
                limits.insert(name.to_owned(), found);
            }

            let Some(probe) = preset.probe_request() else {
                continue;
            };
            spent.requests += 1;
            spent.model = probe.model.clone();
            match self.probe_one(&id, preset, probe).await {
                Ok((input, output)) => {
                    spent.input_tokens += input;
                    spent.output_tokens += output;
                }
                Err(reason) => {
                    warn!(route = %name, credential = %id, %reason, "cannot fetch usage");
                    errors.insert(name.to_owned(), reason);
                }
            }
        }
        Some(Probed {
            spent,
            errors,
            limits,
        })
    }

    /// 上限を書いた経路のうち、枠が読めていないものを聞いて埋める。
    ///
    /// **答えを待つ**。裏で聞いて次のリクエストに回すと、その 1 本は上限を
    /// 判定できないまま外れる。枠照会はトークンを消費しない (DR-0007) ので、
    /// 待っても失うのは往復ぶんの時間だけ。
    ///
    /// 聞く相手がいない経路 (枠照会 API を持たない provider) は、ここを
    /// 素通りしてスナップショット頼みになる。それでも読めなければ、上限の
    /// 判定ができないまま外れる (DR-0019 §6 の安全側)。
    ///
    /// 札 ([`Preset::claim_ask`]) を取れたものだけ聞くので、答えが返らない
    /// 相手に毎リクエスト当たり続けることはない。
    async fn fill_quota_for_capped(&self, routes: &[Arc<Route>], now: i64) {
        for route in routes {
            if !route.needs_quota(now) || route.preset.org_not_allowed(now).is_some() {
                continue;
            }
            let Some(id) = &route.credential else {
                continue;
            };
            let Some(_probing) = route.preset.claim_ask(now) else {
                continue;
            };
            let Some(limits) = self.ask_limits(id, &route.preset).await else {
                continue;
            };
            route.preset.apply_quota(&limits, now_unix());
            info!(
                credential = %id,
                limits = limits.len(),
                "queried quota before judging the pace cap"
            );
        }
    }

    /// 1 つの経路の枠を、専用の口に聞く。
    ///
    /// トークンを使わないので、聞くこと自体が枠を減らさない。読めなければ
    /// `None` を返して先へ進む — 枠が見えないのは不便だが、それで一覧全体を
    /// 返せなくする理由にはならない。
    async fn ask_limits(&self, id: &CredentialId, preset: &Preset) -> Option<Vec<QuotaLimit>> {
        let api = preset.quota_api()?;
        match query_limits(&self.http, &self.credentials, &self.usage_history, id, api).await {
            Ok(limits) => Some(limits),
            Err(e) => {
                warn!(credential = %id, %e, "cannot query the quota");
                None
            }
        }
    }

    /// 枠照会 API を周期ごとに聞き続ける (DR-0044 決定 9)。周期が 0 なら何もしない。
    ///
    /// モデル別の枠は応答ヘッダに出ないので、聞く契機が手動の確認や締め出しの
    /// 周りだけだと、推移の行がまばらになる。
    pub async fn keep_polling_quota(&self) {
        if self.quota_poll_interval.is_zero() {
            return;
        }
        let mut ticker = tokio::time::interval(self.quota_poll_interval);
        // 1 周期が長引いても、溜まった周期をまとめて回さない (同じ相手に続けて聞く
        // ことになる)。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 起動直後の 1 回目は飛ばす。まだ何も流していない。
        ticker.tick().await;
        loop {
            ticker.tick().await;
            self.poll_quota().await;
        }
    }

    /// 定期の照会の 1 周期。前の周期で聞けてから流した credential にだけ聞く。
    ///
    /// 聞けた枠は推移 (DR-0044) と経路のスナップショットの穴埋めに流す。
    /// **締め出しの印は触らない** — 印を作るのは応答を受けたときと、断られた経路の
    /// 様子を聞きに行ったときだけ (DR-0009)。
    ///
    /// 聞くのは credential ごとに 1 回。同じ credential を使う経路が複数あっても、
    /// 枠は credential (アカウント) のものなので 1 回で足り、答えを全部の経路へ渡す。
    ///
    /// Design rationale: 兄弟のプロセス (stable / unstable) と照会を譲り合う仕掛け
    /// (共有ファイルに最後に聞いた時刻を置く、keepalive の `.lock` のような flock)
    /// は持たない。推移は書き手ごとに「自分が流した量」を添えて残すので、片方が
    /// 聞くのを譲ると、譲った側の系列が疎になって 1 段あたりの量が読めなくなる。
    /// 両方が同じ credential で流していた周期だけ照会が 2 回になるが、照会は
    /// トークンを使わず、聞きすぎと言われたら 1 時間控える。
    async fn poll_quota(&self) {
        let active = self.router.active();
        let config = active.config();
        let mut by_credential: std::collections::BTreeMap<&str, Vec<&Arc<Preset>>> =
            std::collections::BTreeMap::new();
        for (name, preset) in active.presets() {
            if preset.quota_api().is_none() {
                continue;
            }
            let Some(credential) = config
                .routes
                .get(name)
                .and_then(|route| route.credential.as_deref())
            else {
                continue;
            };
            by_credential.entry(credential).or_default().push(preset);
        }

        for (credential, presets) in by_credential {
            // 組織ごと断られている間は聞いても断られる (DR-0009)。
            if presets
                .iter()
                .any(|preset| preset.org_not_allowed(now_unix()).is_some())
            {
                continue;
            }
            let requests: u64 = self
                .stats
                .running_totals(credential)
                .values()
                .map(|counters| counters.requests)
                .sum();
            if !self.quota_poll.due(credential, requests) {
                continue;
            }
            let Some(api) = presets.first().and_then(|preset| preset.quota_api()) else {
                continue;
            };
            let id = CredentialId::new(credential);
            match query_limits(&self.http, &self.credentials, &self.usage_history, &id, api).await {
                Ok(limits) => {
                    for preset in &presets {
                        preset.fill_quota(&limits, now_unix());
                    }
                    self.quota_poll.answered(credential, requests);
                    debug!(credential, limits = limits.len(), "polled the quota");
                }
                Err(e) => {
                    let rate_limited =
                        matches!(e, crate::Error::UpstreamStatus { status: 429, .. });
                    warn!(credential, %e, rate_limited, "cannot poll the quota; asking again later");
                    self.quota_poll.failed(credential, rate_limited);
                }
            }
        }
    }

    /// 1 つの経路に投げて、ヘッダを拾う。返すのは消費したトークン。
    async fn probe_one(
        &self,
        id: &CredentialId,
        preset: &Preset,
        probe: ProbeRequest,
    ) -> std::result::Result<(u64, u64), String> {
        let sample = self.sound(id, preset, probe).await?;
        if sample.status != 200 {
            return Err(format!(
                "upstream returned {}: {}",
                sample.status, sample.body
            ));
        }
        Ok((
            sample.usage.get(&TokenKind::input()).unwrap_or(0),
            sample.usage.get(&TokenKind::output()).unwrap_or(0),
        ))
    }

    /// 経路の枠を、裏で聞きに行く。
    ///
    /// 実リクエストは断られている経路に当てない。代わりに枠照会 API
    /// ([`crate::provider::QuotaApi`]) に聞き、返ってきた枠で印を引き直す。
    /// **トークンを使わない**ので、聞くこと自体が枠を減らさない。
    ///
    /// 要求から切り離した仕事として走らせる。要求は途中で消える (クライアントが
    /// 切る) が、聞きに行った結果は次のリクエストのために残したい
    /// ([`crate::credential`] の更新と同じ形)。
    ///
    /// 返すのは走らせた仕事。転送の側は待たない (待つと、この 1 本が聞き終わる
    /// まで遅くなる) が、試験は終わりを見届けられる。
    ///
    /// 札を取れるのは枠照会 API を持つ経路だけなので、ここへ来る相手には
    /// 必ず聞く口がある。
    fn probe_in_background(
        &self,
        id: &CredentialId,
        preset: &Arc<Preset>,
        probing: Probing,
    ) -> tokio::task::JoinHandle<()> {
        let id = id.clone();
        let preset = Arc::clone(preset);
        let http = self.http.clone();
        let credentials = self.credentials.clone();
        let history = Arc::clone(&self.usage_history);

        tokio::spawn(async move {
            // 札は、走り切っても落ちても [`Drop`] で外れる。
            let _probing = probing;
            let Some(api) = preset.quota_api() else {
                return;
            };
            let limits = match query_limits(&http, &credentials, &history, &id, api).await {
                Ok(limits) => limits,
                Err(e) => {
                    // 読めなかった。印は据え置き、期限が来たときの実リクエストに
                    // 判断を任せる。
                    warn!(credential = %id, %e, "cannot query the quota");
                    return;
                }
            };
            preset.apply_quota(&limits, now_unix());
            info!(
                credential = %id,
                limits = limits.len(),
                "queried quota and recalculated the denial"
            );
        })
    }

    /// 組織ごと断られた理由を、裏で聞きに行く。
    ///
    /// 聞くのは理由を答える口 ([`crate::provider::AccountApi`]) で、トークンを
    /// 使わない。答えは期限 `until` の締め出しの理由として経路に控え、利用状況の
    /// 一覧が読む。聞けなければ何も控えない — 一覧は推定の hint のまま出る。
    ///
    /// 要求から切り離した仕事として走らせる ([`Self::probe_in_background`] と
    /// 同じ形)。返すのは走らせた仕事で、転送の側は待たないが、試験は終わりを
    /// 見届けられる。
    fn check_standing_in_background(
        &self,
        id: &CredentialId,
        preset: &Arc<Preset>,
        until: i64,
    ) -> tokio::task::JoinHandle<()> {
        let id = id.clone();
        let preset = Arc::clone(preset);
        let http = self.http.clone();
        let credentials = self.credentials.clone();

        tokio::spawn(async move {
            let Some(api) = preset.account_api() else {
                return;
            };
            let credential = match credentials.acquire(&id).await {
                Ok(credential) => credential,
                Err(e) => {
                    warn!(credential = %id, %e, "cannot prepare credentials to ask why the organization is refused");
                    return;
                }
            };
            match api.standing(&http, &credential).await {
                Ok(standing) => {
                    info!(
                        credential = %id,
                        subscription_status = standing.subscription_status.as_deref().unwrap_or("-"),
                        "asked why the upstream refuses OAuth use for this organization"
                    );
                    preset.record_standing(until, standing);
                }
                Err(e) => {
                    warn!(credential = %id, %e, "cannot ask why the organization is refused");
                }
            }
        })
    }

    /// 最小のリクエストを 1 本投げて、返ってきたものを持ち帰る。
    ///
    /// 何を投げるかは経路が組んだもの ([`ProbeRequest`]) をそのまま使う。
    /// ここで本文やヘッダを作ると、方言を 1 つ知っていることになる。
    async fn sound(
        &self,
        id: &CredentialId,
        preset: &Preset,
        probe: ProbeRequest,
    ) -> std::result::Result<Sample, String> {
        let credential = self
            .credentials
            .acquire(id)
            .await
            .map_err(|e| e.to_string())?;

        let sent = egress::send(&self.http, preset, Some(&credential), probe.request, None)
            .await
            .map_err(|e| e.to_string())?;
        let resp = egress::finish_response(sent)
            .await
            .map_err(|e| e.to_string())?;

        // 上限に当たった応答にも使用率は載る。状態を見る前に拾っておく。
        let status = resp.status;
        let content_type = resp.headers.get("content-type").map(str::to_owned);
        if let Some(snapshot) = preset.observe_quota(&resp.headers, now_unix_ms()) {
            self.observe_usage(id, snapshot).await;
        }

        let raw = egress::collect_body(resp.body)
            .await
            .map_err(|e| e.to_string())?;

        // 消費したトークンの読み方も provider が持つ (DR-0014 §4)。ここで
        // フィールド名を知っていると、方言ごとに分岐が増える。
        let usage = preset
            .metering()
            .usage_observer(content_type.as_deref())
            .and_then(|mut observer| {
                observer.observe(&raw);
                observer.finish().usage
            })
            .unwrap_or_default();

        Ok(Sample {
            status,
            usage,
            body: String::from_utf8_lossy(&raw)
                .chars()
                .take(200)
                .collect::<String>(),
        })
    }
}

/// 受けた 1 本の呼び出し。経路を試すたびに要るものをまとめて持ち回る。
///
/// 個別の引数で渡していくと、経路を試す関数の引数が増え続ける (どの経路でも
/// 同じ中身を渡すので、増えるのは呼び出し側の写経だけになる)。
struct Call<'a> {
    /// ns 認証 `jwt` で通った相手と鍵 (`sub`, `kid`)。
    principal: Option<(&'a str, &'a str)>,
    ns: &'a str,
    /// 解決後の実モデル名。
    model: &'a str,
    /// クライアントが名乗った会話の id。名乗らない相手もいる。
    session_id: Option<String>,
    /// その会話の中で、この 1 本を出した subagent の id。main は `None`。
    agent_id: Option<&'a str>,
    /// 会話系列の識別子。経路を試すたびに作り直さないよう、1 回で取る。
    prefix: Option<String>,
    path: &'a str,
    query: Option<&'a str>,
    body: &'a Value,
    /// このモデルに当たった prompt cache の規則 (DR-0024)。当たらなければ
    /// `None` で、本文には触らない。解決後のモデル名で 1 回引く。
    cache: Option<&'a CacheRule>,
    /// この会話系列 (DR-0012)。会話の id と系列の両方を名乗った相手にしか
    /// 付かない — どちらが欠けても、控えを置く先が決まらない。
    series: Option<keepalive::Series>,
    /// クライアントから受けた本文の形 (DR-0025)。
    shape: RequestShape,
    /// thinking を運ぶ 1 本なら、session の出所と跨ぐときの振る舞い (DR-0035 §3)。
    /// 運ばない 1 本は `None` で、跨ぎの判定も候補の絞りもしない。
    thinking: Option<ThinkingSession>,
    /// クライアントが低優先度で送り、混雑・上限の断りを自分で待つ 1 本か
    /// (DR-0036)。見分け方はクライアント方言の知識なので入口 ([`session`]) が
    /// 読む。立っていれば、429 / 529 で経路を替えず、印も付けず、消費の上限
    /// (DR-0019) にも掛けない。
    low_priority: bool,
    /// 一時ダンプの 1 本 (DR-0038)。upstream から読んだ本文をここへ通す。
    dump: Option<&'a Arc<crate::dump::Capture>>,
    /// upstream へ送った回数。送るたびに 1 つ進め、その番号を一時ダンプの試行の
    /// 番号にする。返す応答を決めた時点の値が、その応答の試行。
    sends: std::sync::atomic::AtomicU64,
}

impl<'a> Call<'a> {
    /// この経路へ送る 1 本が、session の thinking をどう運ぶか (DR-0035 §4)。
    fn crossing(&self, route: &Route) -> Crossing {
        self.thinking
            .as_ref()
            .map_or(Crossing::Unchanged, |thinking| thinking.crossing(route))
    }

    /// 知らせに載せる素性。答えた経路の名前だけが呼び出しごとに変わる。
    fn origin(&'a self, credential: &'a str) -> events::Origin<'a> {
        events::Origin {
            principal: self.principal,
            session_id: self.session_id.as_deref(),
            agent_id: self.agent_id,
            prefix: self.prefix.as_deref(),
            ns: self.ns,
            model: self.model,
            credential,
            // 出した側と cache の寿命 (連鎖も) は、送る経路が決まって
            // 初めて分かる。経路の手前で組む知らせ (全滅の 429 等) には
            // 載らない。
            origin: crate::provider::RequestOrigin::Unknown.as_str(),
            cache_ttl_secs: None,
            cache_notice: None,
            chain: None,
            breakeven: None,
        }
    }

    /// この経路へ送るときの、出した側と効かせる prompt cache 戦略 (DR-0024)。
    ///
    /// 出した側は入力の形で決まり、送り先の経路には依らない。同じ本文を
    /// どの upstream へ通訳しても、出した側は同じ。
    fn cache_view(&self) -> (RequestOrigin, Option<CacheStrategy>) {
        // Responses 形式の本文に、出した側を見分ける手掛かりは無い。入ってきた
        // 形そのものが「codex CLI から来た」という確かな素性になる (DR-0025)。
        let origin = match self.shape {
            RequestShape::Responses => RequestOrigin::Codex,
            RequestShape::Messages => crate::session::messages_origin(self.body),
        };
        (
            origin,
            self.cache.map(|rule| cache::strategy_of(rule, origin)),
        )
    }
}

/// 1 経路へ送った直後の応答と、それに対する応答完了の知らせの下書き。
///
/// 下書きをここで持ち回るのは、素性 (会話・系列・経路・出した側) が揃うのが
/// 送る場所だけだから (DR-0012)。本文の終わり方が分かるのはずっと後なので、
/// 埋まっていない欄を持ったまま応答に付いて回る。
struct Sent {
    response: SentResponse,
    completion: Option<exchange::Completion>,
}

/// トークンを数えるだけの口。会話の往復ではない。
const COUNT_TOKENS: &str = "/count_tokens";

/// 組織ごと断られたときに添える推定 (`auth.hint`)。
///
/// 断りの応答から分かるのは「この組織には許可されていない」までで、その理由は
/// 応答のどこにも無い。別の口 ([`crate::provider::AccountApi`]) に聞けて対処が
/// 言えたときはそちらを出し、言えないときにこれを出す。契約が止まっているのは
/// よくある原因の 1 つでしかないので、断定せずに確かめ先を示す。
const ORG_NOT_ALLOWED_HINT: &str =
    "the organization refuses OAuth use (an inactive subscription is one cause); check the account";

/// この 1 本は会話の往復か (DR-0012)。
///
/// 転送のうち、応答に「ターンの終わり」があるのは会話そのものだけ。トークンを
/// 数える口は転送ではあっても会話ではないので、閉じた知らせを出さない — 出すと、
/// 見る側が「クライアントは入力待ちに戻った」と誤って読む。
fn is_conversation(path: &str) -> bool {
    !path.ends_with(COUNT_TOKENS)
}

/// 送り直しの控えを、cache に乗った 1 本にだけ置く役 (DR-0027 決定 8)。
///
/// 控えるかどうかは応答の usage でしか決まらないので、支度した控えをここで
/// 抱えて結果を待つ。`cache_control` の無い本文は上流で cache に乗らず
/// (`none`)、それを 55 分ごとに送り直しても延びるものは無い — 全量入力を
/// 繰り返し払うだけになる。
struct Keeping {
    keepalive: Arc<keepalive::Keepalive>,
    /// 置く控え。置くのは 1 度きりなので、取り出したら空になる。
    sent: Mutex<Option<keepalive::Sent>>,
}

impl exchange::CacheWitness for Keeping {
    fn settled(&self, response: &events::Response, usage: Option<&TokenUsage>) {
        let Some(sent) = self.sent.lock().unwrap().take() else {
            return;
        };
        let cache = response.cache;
        if !cache.on_cache() {
            debug!(
                session = %sent.series.session_id,
                prefix = %sent.series.prefix,
                cache = cache.as_str(),
                "this request did not land on the cache; not keeping it"
            );
            // 送る前に連鎖を知らせてある。控えないまま黙ると、見る側はその
            // 見立てを描き続ける (DR-0027 決定 8)。本文は研究用に取っておく —
            // `cache_control` を持つのに乗らない系列が実際にある。
            self.keepalive.not_landed(
                sent,
                keepalive::Evidence {
                    cache,
                    status: response.status,
                    usage: usage.cloned(),
                },
            );
            return;
        }
        self.keepalive.armed_by_request(sent);
    }
}

/// 1 経路を試した結果。受け入れた応答と、応答完了の知らせの下書き。
struct Attempt {
    response: Response,
    completion: Option<exchange::Completion>,
}

impl Attempt {
    /// 受け入れられる応答なら [`Attempt`]、そうでなければ次の経路へ。
    fn of(
        response: Response,
        completion: Option<exchange::Completion>,
        low_priority: bool,
    ) -> std::result::Result<Self, Switch> {
        accept_or_switch(response, low_priority).map(|response| Self {
            response,
            completion,
        })
    }
}

/// プローブが持ち帰ったもの。
struct Sample {
    status: u16,
    /// 消費したトークン。2xx のときだけ載る。
    usage: TokenUsage,
    /// 本文の頭。断られた理由を説明に使う。
    body: String,
}

/// 転送した結果。応答と、それを出した経路の身元。
///
/// 身元を応答と別に持つのは、使用量の集計が「どの credential のどのモデルか」で
/// 束ねるのに対し、[`Response`] は HTTP の応答そのもの (状態・ヘッダ・本文) を
/// 表すため。集計の都合を応答の型に混ぜると、転送に関係のない項目が
/// upstream の応答を表す構造体に溜まっていく (DR-0011)。
impl<P: CredentialPersistence> keepalive::Sender for Gateway<P> {
    fn send<'a>(&'a self, kept: &'a keepalive::Kept) -> egress::BoxFuture<'a, keepalive::Outcome> {
        Box::pin(async move { self.send_keepalive(kept).await })
    }
}

/// 控えに持ち回してはいけないヘッダか。
///
/// 認証は送るたびに経路が付け直す (DR-0027 決定 1 の「認証差し替え後の形」)。
/// 控えに残すと、期限の切れた token を抱えたまま送り直すことになる。一時ダンプも
/// 同じ述語で落とす (DR-0038 決定 8)。
/// 交渉 (DR-0003) がヘッダに加えた書き換えを、一時ダンプの `request_rewrites`
/// (DR-0038 決定 7) の形にする。ダンプしていない 1 本では組まない。
///
/// - `headers`: 受けたヘッダから変わった分。reference `proxy-dump-design` の
///   `{op, name, value?}` の配列で、認証系 ([`is_authorization`]) は載せない
/// - `beta_dropped`: 落としたフラグと理由の `{flag, reason}` の配列。`reason` は
///   `default` (経路の既定の拒否) / `learned` (credential が覚えた拒否) /
///   `retry` (この 1 本の 400 で拒否され、送り直しで落とした)
///
/// `retried` は送り直しの時に、この 1 本の 400 で責めたフラグ。
fn negotiated_rewrites(
    call: &Call<'_>,
    received: &[(String, String)],
    sending: &Headers,
    prepared: &crate::provider::Prepared,
    retried: &[String],
) -> serde_json::Map<String, Value> {
    let mut rewrites = serde_json::Map::new();
    if call.dump.is_none() {
        return rewrites;
    }
    let changed = header_rewrites(received, sending.as_slice());
    if !changed.is_empty() {
        rewrites.insert("headers".to_owned(), Value::Array(changed));
    }
    if !prepared.dropped.is_empty() {
        let dropped = prepared
            .dropped
            .iter()
            .map(|(flag, why)| {
                let reason = match why {
                    _ if retried.contains(flag) => "retry",
                    crate::provider::Dropped::Default => "default",
                    crate::provider::Dropped::Learned => "learned",
                };
                serde_json::json!({"flag": flag, "reason": reason})
            })
            .collect();
        rewrites.insert("beta_dropped".to_owned(), Value::Array(dropped));
    }
    rewrites
}

/// 受けたヘッダと送るヘッダの差分を `{op, name, value?}` の並びにする。名前は
/// 大文字小文字を区別せず、受けた順・送る順に 1 度ずつ見る。値の並びが変わった
/// 名前は、送る値が無ければ `remove`、あれば最初を `set`・残りを `add` にする。
fn header_rewrites(received: &[(String, String)], sending: &[(String, String)]) -> Vec<Value> {
    let values = |headers: &[(String, String)], name: &str| -> Vec<String> {
        headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .collect()
    };
    let mut seen: Vec<String> = Vec::new();
    let mut ops = Vec::new();
    for (name, _) in received.iter().chain(sending) {
        let lower = name.to_ascii_lowercase();
        if seen.contains(&lower) || is_authorization(&lower) {
            continue;
        }
        seen.push(lower);
        let before = values(received, name);
        let after = values(sending, name);
        if before == after {
            continue;
        }
        if after.is_empty() {
            ops.push(serde_json::json!({"op": "remove", "name": name}));
        }
        for (i, value) in after.into_iter().enumerate() {
            let op = if i == 0 { "set" } else { "add" };
            ops.push(serde_json::json!({"op": op, "name": name, "value": value}));
        }
    }
    ops
}

pub(crate) fn is_authorization(name: &str) -> bool {
    const SECRETS: [&str; 4] = [
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "cookie",
    ];
    SECRETS
        .iter()
        .any(|secret| name.eq_ignore_ascii_case(secret))
}

struct RouterReach(Arc<Router>);

impl keepalive::Reachable for RouterReach {
    fn usable<'a>(&'a self, bound: &'a keepalive::Bound) -> crate::egress::BoxFuture<'a, bool> {
        Box::pin(async move {
            self.0
                .usable(&bound.ns, &bound.model, &bound.route, now_unix())
                .await
        })
    }
}

/// 受け口が受け取った 1 本の宛先と形。
///
/// `path` は `/v1/messages` のようなクライアントが叩いたパス、`shape` はその
/// パスで受けた本文の形 (DR-0025)。**`shape` を `path` から起こさない** — どの
/// 受け口をどの形で生やしたかを知っているのは受け口を作った側だけで、転送側で
/// 文字列から復元すると受け口の一覧が 2 箇所に散る。3 つを 1 つにまとめて
/// 持ち回るのは、どれも「クライアントが叩いた 1 本」を指す同じ 1 組だから。
#[derive(Debug, Clone, Copy)]
pub struct Ingress<'a> {
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub shape: RequestShape,
}

pub struct Forwarded {
    pub response: Response,
    /// この応答を出した credential。relay 型のように認証情報を持たない経路は
    /// `None`。
    pub credential: Option<CredentialId>,
    /// この応答を出した経路名。
    pub route: String,
    /// 解決後の実モデル名。短い名前 (`opus`) はここでは解決済み。
    pub model: String,
    /// この応答の本文から usage を読む役。集計しない応答では `None`。
    ///
    /// 作れるのは応答を出した provider だけなので、応答と一緒に持ち回る。
    /// 本文へ挟むのは受け取り口 ([`crate::exchange::observe`])。
    pub usage: Option<Box<dyn UsageObserver>>,
    /// この応答を出した経路がこのモデルに当てる単価。経路の答えでない応答
    /// (断り) と、単価の分からないモデルでは `None`。
    ///
    /// 積むときに 1 本ずつの単価の区分 (prompt の長さ) を判定するのに使う
    /// ([`crate::stats::Stats::record`])。`usage` と同じく答えた provider が
    /// 知っているもの (DR-0014 §4) なので、一緒に持ち回る。
    pub pricing: Option<Pricing>,
    /// この本文へ効かせた prompt cache 戦略 (DR-0024)。規則に当たらなければ
    /// `None` で、本文には触っていない。
    pub cache_strategy: Option<CacheStrategy>,
    /// この 1 本を出した側 (`main` / `sub` / `unknown`、DR-0024)。
    pub origin: String,
    /// この 1 本が残すプレフィックスの寿命 (秒)。
    pub cache_ttl_secs: Option<u64>,
    /// 応答が閉じたときに流す知らせの下書き (DR-0012)。
    ///
    /// 埋まっていないのは終わった時刻と終わり方だけで、受け取り口が本文の
    /// 終端で閉じて流す。upstream へ送っていない応答 (経路の手前で組んだ
    /// 断り) では `None` — 閉じる本文が無い。
    pub completion: Option<exchange::Completion>,
}

impl std::fmt::Debug for Forwarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forwarded")
            .field("response", &self.response)
            .field("credential", &self.credential)
            .field("route", &self.route)
            .field("model", &self.model)
            .field("usage", &self.usage.is_some())
            .field("cache_strategy", &self.cache_strategy)
            .field("origin", &self.origin)
            .finish()
    }
}

/// この応答の本文から usage を読む役を作る。
///
/// 読めない content-type かどうかは provider が決める。ここが決めるのは
/// **2xx だけを覗く**ことだけ — エラーの本文に usage は載らないので、読んでも
/// 取れないものに層を重ねない (DR-0011)。
fn usage_observer(preset: &Preset, resp: &Response) -> Option<Box<dyn UsageObserver>> {
    if resp.status / 100 != 2 {
        return None;
    }
    preset
        .metering()
        .usage_observer(resp.headers.get("content-type"))
}

/// プローブの結果。消費した分と、credential ごとの失敗。
struct Probed {
    spent: quota::Probe,
    errors: std::collections::BTreeMap<String, String>,
    /// 専用の口から聞いた枠。聞けた credential の分だけ入る。
    limits: std::collections::BTreeMap<String, Vec<QuotaLimit>>,
}

/// 集計の 1 行の単価を、その行を出した経路へ聞く役。
///
/// 単価表は provider の側にあり (DR-0014 §4)、経路を持つのは走っている設定
/// なので、両者を繋ぐのがここの仕事になる。
struct RoutePricing<'a>(&'a crate::router::Active);

impl PricingSource for RoutePricing<'_> {
    fn pricing(&self, credential: &str, model: &str) -> Option<Pricing> {
        if let Some(preset) = self.0.preset(credential) {
            return preset.metering().pricing(model);
        }
        // 認証情報を持たない経路 ([`crate::stats::NO_CREDENTIAL`]) や、設定から
        // 消えた名前の分。どの経路が答えたかは記録に残らないので、そのモデルに
        // 値を付けられる経路を探す。付けられる経路が 1 つも無ければ欄は出ない。
        self.0
            .presets()
            .find_map(|(_, preset)| preset.metering().pricing(model))
    }
}

fn client_error_response(
    mut response: Response,
    error: crate::provider::ClientError,
) -> Result<Response> {
    response.status = error.status;
    response.headers.set("content-type", "application/json");
    let body = serde_json::to_vec(&serde_json::json!({
        "type": "error",
        "error": {"type": error.kind, "message": error.message}
    }))?;
    response.body = futures_util::stream::once(async move { Ok(bytes::Bytes::from(body)) }).boxed();
    Ok(response)
}

/// 次の経路へ回す理由。
struct Switch {
    reason: String,
    /// この経路に断られた応答。本文から provider 固有の期限を読んだ後も、
    /// 次の経路が全滅したときにクライアントへ返せる形で持ち回る。
    denial: Option<Response>,
    client_error: Option<Box<crate::provider::ClientError>>,
}

impl Switch {
    /// 応答を伴わない切り替え (経路断・送信できなかった等)。
    fn to_next(reason: String) -> Self {
        Self {
            reason,
            denial: None,
            client_error: None,
        }
    }
}

/// 1 経路を試して失敗したとき、次の経路へ進むか、ここで打ち切るか。
enum Failure {
    Switch(Switch),
    /// 本文そのものの問題。どの経路でも同じ結果なので、呼び出し元へ返す。
    Refuse(Error),
}

impl From<Switch> for Failure {
    fn from(switch: Switch) -> Self {
        Self::Switch(switch)
    }
}

/// この応答をクライアントへ返すか、別の経路を試すか。
///
/// `low_priority` は、クライアントが断りを自分で待つと言っている 1 本
/// ([`is_wait_answer`])。
fn accept_or_switch(resp: Response, low_priority: bool) -> std::result::Result<Response, Switch> {
    let reason = format!("upstream returned {}", resp.status);
    if should_try_next(resp.status) {
        return Err(Switch::to_next(reason));
    }
    if low_priority && is_wait_answer(resp.status) {
        return Ok(resp);
    }
    if is_route_denial(resp.status) {
        return Err(Switch {
            reason,
            denial: Some(resp),
            client_error: None,
        });
    }
    Ok(resp)
}

/// この状態なら別の upstream を試す価値があるか。
///
/// 経路が断たれている場合だけ切り替える。応答を持ち回る値打ちのない失敗で、
/// 中身は捨てる。断られた応答を残したまま切り替えるものは
/// [`is_route_denial`] が見る。
fn should_try_next(status: u16) -> bool {
    // 501 (未実装) は除く。別の経路に替えても実装されていないものは動かない。
    matches!(status, 500 | 502..=504)
}

/// この経路には断られたが、別の経路なら通りうるか。
///
/// 上限もトークンの有効性も混み具合も、この経路の向こう側 (アカウントと
/// 宛先) に付く。並んでいる認証情報は別のアカウントで、宛先も分かれているので、
/// ここが断ったことは次が断ることを意味しない。
///
/// - 401 / 403: upstream との認証の話。クライアント側の認証は gateway が
///   namespace のトークンで別に確かめている
/// - 429: 上限はアカウント単位
/// - 529: 宛先の混み具合。宛先が分かれている構成では、片方が詰まっていても
///   もう片方は空いている (実測 2026-07-29)
///
/// 応答は捨てずに持ち回る。全部断られたときは、これをそのまま返す。
fn is_route_denial(status: u16) -> bool {
    matches!(status, 401 | 403 | 429 | 529)
}

/// 低優先度で送った 1 本なら、経路を替えずにそのまま返す断りか (DR-0036)。
///
/// 低優先度枠の上流は、混んでいる・枠を待てば通る 1 本を 429 / 529 で返し、
/// 待つ長さと理由を応答ヘッダに載せる。クライアントはそれを読んで自分で待ち、
/// 同じ 1 本を送り直す。ここで別の経路へ回すと、待てば通った 1 本で別の
/// アカウントの枠を使い、印を付けた後の 1 本はこちらが組む 429 (待つための
/// ヘッダが無い) に化ける。
///
/// 待っても直らない断り (401 / 403) と経路断 (5xx) は含めない。そちらは
/// 優先度に依らず、別の経路へ回す価値がある (DR-0009)。
fn is_wait_answer(status: u16) -> bool {
    matches!(status, 429 | 529)
}

struct WebLoginSession {
    name: String,
    expires_at: i64,
    auth: WebAuthorization,
}

fn add_login_path(auth: &mut Option<quota::AuthState>, supports_web_login: bool, id: &str) {
    let Some(auth) = auth else { return };
    if auth.status != quota::AuthStatus::ReloginRequired || !supports_web_login {
        return;
    }
    let mut url =
        url::Url::parse("http://local/llm-gateway/login").expect("the login URL base is constant");
    url.path_segments_mut()
        .expect("an HTTP URL accepts path segments")
        .push(id)
        .push("start");
    auth.login_path = Some(url.path().to_owned());
}

fn mark_expired_windows(snapshot: &mut quota::Snapshot, now_ms: i64) {
    for window in [snapshot.five_hour.as_mut(), snapshot.seven_day.as_mut()]
        .into_iter()
        .flatten()
    {
        window.expired = window.reset.is_some_and(|reset| reset < now_ms);
    }
}

/// 1 つの credential の枠を、枠照会 API に聞く。トークンを使わない。
///
/// 聞けた枠は推移にも残す (DR-0044)。モデル別の枠はこの口にしか出ないので、
/// 照会の契機 (一覧の確認、上限の判定の前、締め出し中の様子見、定期の照会) は
/// どれもここを通す — 残し忘れた契機があると、その分だけ推移の行が欠ける。
///
/// 失敗は呼び出し側へ返す (ログも呼び出し側)。定期の照会は失敗の種類 (429) で
/// 控え方を変える。
async fn query_limits<P: CredentialPersistence>(
    http: &reqwest::Client,
    credentials: &CredentialStore<P>,
    history: &UsageHistory,
    id: &CredentialId,
    api: &dyn crate::provider::QuotaApi,
) -> Result<Vec<QuotaLimit>> {
    let credential = credentials.acquire(id).await?;
    let limits = api.fetch(http, &credential).await?;
    history.observe_limits(id, &limits, now_unix_ms());
    Ok(limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::stored::{CodexTokens, OauthTokens, Payload};
    use crate::credential::time::{format_rfc3339, now_unix};
    use crate::credential::{Persistence, StoredCredential};
    use crate::denial::{self, Availability, Denial, Reason, Scope};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 何度目の要求かで応答を変えられる試験用 upstream。
    ///
    /// 受け取った要求も覚えておく。何を送ったか (どのヘッダが載っていたか) を
    /// 確かめないと、落としたつもりで載せたままの取り違えに気づけない。
    struct FakeUpstream {
        url: String,
        hits: Arc<AtomicUsize>,
        requests: Arc<StdMutex<Vec<String>>>,
        /// 一覧 (discovery) の問い合わせが届いた数を配る合図。転送とは別に持つ。
        listed: Arc<tokio::sync::Semaphore>,
        /// 届いた要求の数を配る合図。裏で走る仕事の到着を、時間で待たずに掴む。
        ///
        /// 数が積み上がる形にしておく。「1 本届いた」を配るだけだと、待ち始める
        /// 前に 2 本届いた場合に 2 本目を取り逃がす。
        arrived: Arc<tokio::sync::Semaphore>,
    }

    /// discovery の問い合わせに返す一覧。転送の試験と混ぜない。
    const MODELS: &str = r#"{"data":[{"id":"m","created_at":"2026-07-24T00:00:00Z"}]}"#;

    impl FakeUpstream {
        /// `status` を返し続ける。
        async fn always(status: u16) -> Self {
            Self::start(move |_, _| (status, body_for(status))).await
        }

        /// 最初の 1 回だけ `first`、以降 `rest`。
        async fn then(first: u16, rest: u16) -> Self {
            Self::start(move |n, _| {
                let s = if n == 1 { first } else { rest };
                (s, body_for(s))
            })
            .await
        }

        async fn start(
            respond: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            Self::start_with_headers(&[], respond).await
        }

        /// 応答に毎回載せるヘッダを添えて立てる。
        ///
        /// `retry-after` のように、状態コードだけでは伝わらないものが
        /// クライアントまで残るかを確かめるのに使う。
        async fn start_with_headers(
            extra: &[(&str, &str)],
            respond: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            Self::start_with_content_type("application/json", extra, respond).await
        }

        async fn start_sse(
            respond: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            Self::start_with_content_type("text/event-stream", &[], respond).await
        }

        async fn start_with_content_type(
            content_type: &'static str,
            extra: &[(&str, &str)],
            respond: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            Self::start_with_delay(content_type, extra, std::time::Duration::ZERO, respond).await
        }

        async fn start_with_delay(
            content_type: &'static str,
            extra: &[(&str, &str)],
            delay: std::time::Duration,
            respond: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            let extra: Arc<String> =
                Arc::new(extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let arrived = Arc::new(tokio::sync::Semaphore::new(0));
            let listed = Arc::new(tokio::sync::Semaphore::new(0));
            let counter = Arc::clone(&hits);
            let seen = Arc::clone(&requests);
            let bell = Arc::clone(&arrived);
            let listing_bell = Arc::clone(&listed);
            let respond = Arc::new(respond);

            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return;
                    };
                    let counter = Arc::clone(&counter);
                    let seen = Arc::clone(&seen);
                    let bell = Arc::clone(&bell);
                    let listing_bell = Arc::clone(&listing_bell);
                    let respond = Arc::clone(&respond);
                    let extra = Arc::clone(&extra);
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                        let mut buf = vec![0u8; 65536];
                        let read = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..read]).into_owned();

                        // 一覧の問い合わせは数に入れない (転送だけ数える)。
                        let (status, body) = if req.starts_with("GET /v1/models") {
                            listing_bell.add_permits(1);
                            (200, MODELS.to_owned())
                        } else {
                            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                            let answer = respond(n, &req);
                            seen.lock().unwrap().push(req);
                            // 数を足すので、待ち始めるのが後でも取り逃がさない。
                            bell.add_permits(1);
                            answer
                        };

                        tokio::time::sleep(delay).await;
                        let resp = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\n\
content-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                    });
                }
            });

            Self {
                url: format!("http://{addr}"),
                hits,
                requests,
                listed,
                arrived,
            }
        }

        /// 次の一覧 (discovery) の問い合わせが届くまで待つ。
        async fn next_listing(&self) {
            self.listed.acquire().await.expect("never closes").forget();
        }

        /// まだ受け取っていない一覧の問い合わせの数。
        fn listings(&self) -> usize {
            self.listed.available_permits()
        }

        /// 次の要求が届くまで待つ。
        async fn next_request(&self) {
            self.arrived.acquire().await.expect("never closes").forget();
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        /// 受け取った要求 (ヘッダを含む生のまま)。
        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }

        /// 転送だけを数える。裏で走る枠の問い合わせと混ぜない。
        fn forwards(&self) -> usize {
            self.requests()
                .iter()
                .filter(|req| req.starts_with("POST /v1/messages"))
                .count()
        }
    }

    fn body_for(status: u16) -> String {
        if status == 200 {
            r#"{"type":"message","content":[{"type":"text","text":"ok"}]}"#.to_owned()
        } else {
            format!(r#"{{"type":"error","error":{{"message":"status {status}"}}}}"#)
        }
    }

    /// cache の結果が載った 200 の本文。
    ///
    /// 読めた分・書いた分をそのまま usage に出す。控えるかどうかはここでしか
    /// 決まらない (DR-0027 決定 8) ので、cache に乗った 1 本と乗らなかった
    /// 1 本を作り分けるのに使う。
    fn body_with_cache(read: u64, written: u64) -> String {
        format!(
            r#"{{"type":"message","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":{read},"cache_creation_input_tokens":{written}}}}}"#
        )
    }

    /// 応答を最後まで流して、usage を読み切らせる。
    ///
    /// server がクライアントへ中継しながらやっていること
    /// ([`crate::exchange::observe`]) を、テストから 1 本だけ真似る。cache の
    /// 結果は本文を読み終えるまで出ないので、控えの有無を見る試験はここを
    /// 通さないと何も起きない。
    async fn drain(gw: &Gateway<StaticStore>, forwarded: Forwarded) {
        let mut body = exchange::observe(
            forwarded.response.body,
            forwarded.usage,
            Arc::clone(gw.stats()),
            exchange::Attribution {
                at: now_unix(),
                credential: forwarded.credential.as_ref().map(CredentialId::as_str),
                model: &forwarded.model,
                origin: &forwarded.origin,
                pricing: forwarded.pricing.as_ref(),
            },
            tracing::Span::none(),
        )
        .with_completion(forwarded.completion);
        while body.next().await.is_some() {}
    }

    /// 常に有効な認証情報を返す置き場。保存された内容は覚えておく。
    #[derive(Clone)]
    struct StaticStore {
        credential: Arc<StdMutex<StoredCredential>>,
        /// 置き場の版 (DR-0010)。`touch` で進めると、別のプロセスが
        /// ファイルを書き換えた状況になる。
        version: Arc<AtomicUsize>,
    }

    impl StaticStore {
        fn new() -> Self {
            Self::holding(valid_credential())
        }

        fn holding(c: StoredCredential) -> Self {
            Self {
                credential: Arc::new(StdMutex::new(c)),
                version: Arc::new(AtomicUsize::new(1)),
            }
        }

        /// 中身を入れ替えずに版だけ進める (= `llm-gateway login` が書いた後)。
        fn touch(&self) {
            self.version.fetch_add(1, Ordering::SeqCst);
        }

        /// 最後に保存された内容。
        fn saved(&self) -> StoredCredential {
            self.credential.lock().unwrap().clone()
        }
    }

    fn valid_credential() -> StoredCredential {
        StoredCredential::new(Payload::ClaudeOauth(OauthTokens {
            access_token: "tok".into(),
            refresh_token: "rt".into(),
            // 十分先。更新に入らせない。
            expired: "2099-01-01T00:00:00Z".into(),
            email: "a@b.c".into(),
            extra: Default::default(),
        }))
    }

    fn valid_codex_credential() -> StoredCredential {
        StoredCredential::new(Payload::CodexOauth(CodexTokens {
            oauth: OauthTokens {
                access_token: "tok".into(),
                refresh_token: "rt".into(),
                expired: "2099-01-01T00:00:00Z".into(),
                email: "a@b.c".into(),
                extra: Default::default(),
            },
            id_token: None,
            account_id: Some("acc-1".to_owned()),
        }))
    }

    impl Persistence for StaticStore {
        type Value = StoredCredential;
        /// 置き場を共有する相手がいないので、締め出すものが無い。
        type Guard = ();

        fn load(&self, _id: &CredentialId) -> gateway_core::Result<StoredCredential> {
            Ok(self.credential.lock().unwrap().clone())
        }
        fn reload(&self, _guard: &()) -> gateway_core::Result<StoredCredential> {
            Ok(self.credential.lock().unwrap().clone())
        }
        fn store(&self, _guard: &(), v: &StoredCredential) -> gateway_core::Result<()> {
            *self.credential.lock().unwrap() = v.clone();
            Ok(())
        }
        fn list(&self) -> gateway_core::Result<Vec<CredentialId>> {
            Ok(vec![])
        }
        fn lock(&self, _id: &CredentialId) -> gateway_core::Result<Self::Guard> {
            Ok(())
        }
        /// 版は `touch` でしか動かない。書き換えるのは自分だけなので、
        /// 進めない限り控えを疑う理由が無い。
        fn version(&self, _id: &CredentialId) -> Option<u64> {
            Some(self.version.load(Ordering::SeqCst) as u64)
        }
    }

    /// discovery を済ませた状態で返す。
    ///
    /// 試験では relay 型を使う。upstream に一覧を聞きに行かず、設定に
    /// 書いたモデルをそのまま扱うので、偽の upstream 1 つで完結する。
    /// 認証情報が要る経路を試すときだけ `claude_oauth` を使う。
    /// 試験用の gateway と、跨ぎを設定した試験の出所の置き場 (落とすと消える)。
    struct Rig {
        gateway: Gateway<StaticStore>,
        _locks: Option<tempfile::TempDir>,
    }

    impl std::ops::Deref for Rig {
        type Target = Gateway<StaticStore>;

        fn deref(&self) -> &Gateway<StaticStore> {
            &self.gateway
        }
    }

    async fn gateway(config_toml: &str) -> Rig {
        gateway_with(config_toml, StaticStore::new()).await
    }

    async fn gateway_with(config_toml: &str, store: StaticStore) -> Rig {
        let mut config: Config = toml::from_str(config_toml).unwrap();
        // 跨ぎを設定した試験は thinking を運ぶ本文を送り、session の出所を書く。
        // 試験どうしで同じ session を見ないよう、書き先を試験ごとに分ける (他の
        // 試験は読み直しで `[stats]` を比べるので触らない)。
        let locks = (config.stats.dir.is_none() && config_toml.contains("on_thinking_crossing"))
            .then(|| tempfile::tempdir().unwrap());
        if let Some(locks) = &locks {
            config.stats.dir = Some(locks.path().to_owned());
        }
        config.validate().unwrap();
        let gw = Gateway::new(&config, store).unwrap();
        gw.refresh_models().await;
        Rig {
            gateway: gw,
            _locks: locks,
        }
    }

    /// 名前で経路の preset を引く。状態 (締め出し・枠) を持っている実体。
    fn preset_of<P: CredentialPersistence>(gw: &Gateway<P>, name: &str) -> Arc<Preset> {
        Arc::clone(gw.router.active().preset(name).expect("present in config"))
    }

    /// 流れた 1 件を、転送の知らせとして読む。
    fn announced(notice: events::Notice) -> events::Event {
        notice.request().expect("a forwarding notice").clone()
    }

    /// 転送の試験で使う namespace 名。
    const NS: &str = crate::config::DEFAULT_NAMESPACE;

    /// 既定の namespace。
    fn ns<P: CredentialPersistence>(gw: &Gateway<P>) -> NamespaceView {
        gw.namespace(NS).expect("the default always exists")
    }

    /// 試験のリクエストが名乗るモデル。
    const MODEL: &str = "m";

    /// 窓が塞がっている印 (経路全体)。
    fn window_closed(until: i64) -> Denial {
        Denial {
            until,
            reason: Reason::Limited,
            scope: Scope::Everything,
        }
    }

    fn request() -> Value {
        json!({
            "model": "m",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hi"}],
            "metadata": {"user_id": r#"{"session_id":"s1"}"#},
        })
    }

    async fn body_text(resp: Response) -> String {
        String::from_utf8(egress::collect_body(resp.body).await.unwrap()).unwrap()
    }

    /// 経路が断たれた状態だけ次へ回す。
    #[test]
    fn switches_only_on_upstream_outage() {
        for status in [500, 502, 503, 504] {
            assert!(
                should_try_next(status),
                "{status} is treated as a route denial"
            );
        }
        assert!(
            !should_try_next(501),
            "not-implemented is not-implemented on another route too"
        );
        for status in [200, 201, 204, 400, 404, 422] {
            assert!(
                !should_try_next(status),
                "{status} does not try the next route"
            );
        }
    }

    /// この経路に断られた分は、経路断とは別に扱う (応答を持ち回る側)。
    #[test]
    fn route_denials_are_told_apart_from_outages() {
        for status in [401, 403, 429, 529] {
            assert!(is_route_denial(status), "{status} was denied by this route");
            assert!(!should_try_next(status), "{status} is not a route denial");
        }
        for status in [200, 400, 404, 422, 500, 502, 503, 504] {
            assert!(
                !is_route_denial(status),
                "{status} is not the route's fault"
            );
        }
    }

    #[tokio::test]
    async fn forwards_to_the_first_route() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            up.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert!(body_text(resp.response).await.contains("ok"));
        assert_eq!(up.hits(), 1);
    }

    /// 通った応答には、本文 usage を読む役が付いてくる。
    ///
    /// 役を作れるのは方言を知っている provider だけなので、受け取り口が
    /// 自前で読む形にはしない (DR-0014 §4)。
    #[tokio::test]
    async fn a_successful_response_carries_a_usage_observer() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.response.status, 200);
        assert!(forwarded.usage.is_some(), "a metering role is attached");
    }

    /// 断られた応答には役を付けない。エラーの本文に usage は載らない。
    #[tokio::test]
    async fn a_denied_response_carries_no_usage_observer() {
        let up = FakeUpstream::always(429).await;
        let gw = gateway(&one_credential(&up.url)).await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.response.status, 429);
        assert!(
            forwarded.usage.is_none(),
            "does not peek at what cannot be read anyway"
        );
    }

    /// 組織ごと断る 403 は、その場で経路を締め出す (実測 2026-09-09)。
    ///
    /// 印を付けないと、以降のすべてのリクエストがここへ当たってから次へ回る。
    #[tokio::test]
    async fn an_org_refusal_holds_the_route_after_the_first_refusal() {
        let up = FakeUpstream::start(|_, _| {
            (
                403,
                r#"{"type":"error","error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this organization."}}"#
                    .to_owned(),
            )
        })
        .await;
        let gw = gateway(&one_credential(&up.url)).await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            forwarded.response.status, 403,
            "the refusal still reaches the client as-is"
        );
        let now = now_unix();
        assert_eq!(
            preset_of(&gw, "a").org_not_allowed(now),
            Some(now + crate::denial::ORG_NOT_ALLOWED_COOLDOWN),
            "the next request does not pay another round trip to learn the same thing"
        );
    }

    /// 自前で組んだ 429 (全滅) にも役は付かない。upstream を叩いていない。
    #[tokio::test]
    async fn the_self_made_denial_carries_no_usage_observer() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;

        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100), now);

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.response.status, 429);
        assert!(forwarded.usage.is_none());
        assert_eq!(up.hits(), 0, "not hit");
    }

    /// 通った経路の認証情報が応答に付いてくる。使用量をこの鍵で束ねる。
    #[tokio::test]
    async fn a_forwarded_response_names_the_credential_that_answered() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{}"

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            up.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert_eq!(
            resp.credential.as_ref().map(CredentialId::as_str),
            Some("a"),
            "which credential answered"
        );
    }

    /// モデル名は**解決後**のものが付く。
    ///
    /// 短い名前のまま集計すると、同じモデルが別名の数だけ行に分かれる。
    #[tokio::test]
    async fn a_forwarded_response_carries_the_resolved_model() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["claude-opus-5"]

[ns.default.aliases]
opus = "claude-opus-*"
"#,
            up.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({"model": "opus", "max_tokens": 8, "messages": []}),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert_eq!(
            resp.model, "claude-opus-5",
            "the resolved model name, not the short name"
        );
    }

    /// 認証情報を持たない経路 (relay) は `None`。集計側で「持ち主なし」に振る。
    #[tokio::test]
    async fn a_route_without_a_credential_has_no_owner() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            up.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.credential, None);
        assert_eq!(resp.model, "m");
    }

    /// 断られた応答を透過するときも、同じ形 (応答 + 身元) で返る。
    ///
    /// 身元が付くのは形を揃えるためで、集計に乗るという意味ではない
    /// (断られた応答は集計されない、DR-0011)。
    #[tokio::test]
    async fn a_passed_through_denial_still_names_the_route() {
        let denying = FakeUpstream::always(429).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            denying.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!(
            resp.model, "m",
            "the model name is attached to a denial too"
        );
        assert_eq!(resp.credential, None, "no owner since it's a relay type");
    }

    /// 本文内エラーだけを Anthropic error JSON へ変え、upstream の message は失わない。
    #[tokio::test]
    async fn an_in_body_error_becomes_an_anthropic_error_response() {
        let response = Response {
            status: 200,
            headers: Headers::new(vec![(
                "content-type".to_owned(),
                "text/event-stream".to_owned(),
            )]),
            body: futures_util::stream::empty().boxed(),
        };
        let response = client_error_response(
            response,
            crate::provider::ClientError {
                status: 502,
                kind: "api_error".to_owned(),
                message: "upstream detail".to_owned(),
            },
        )
        .unwrap();

        assert_eq!(response.status, 502);
        assert_eq!(
            response.headers.get("content-type"),
            Some("application/json")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body_text(response).await).unwrap(),
            serde_json::json!({
                "type": "error",
                "error": {"type": "api_error", "message": "upstream detail"}
            })
        );
    }

    /// 経路が断たれていたら次を試す。
    #[tokio::test]
    async fn falls_back_when_upstream_is_down() {
        let down = FakeUpstream::always(503).await;
        let alive = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.down]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.alive]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["down", "alive"]
"#,
            down.url, alive.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert_eq!(down.hits(), 1, "tried first");
        assert_eq!(alive.hits(), 1, "moved on since it was down");
    }

    /// 繋がらない先も飛ばす。
    #[tokio::test]
    async fn falls_back_when_upstream_is_unreachable() {
        let alive = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.nowhere]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[routes.alive]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["nowhere", "alive"]
"#,
            alive.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 200);
    }

    /// リクエスト側の誤りは、そのままクライアントへ返す。
    /// 経路を替えても直らないので、他を試すのは無駄。
    #[tokio::test]
    async fn client_error_is_returned_without_retry() {
        let up = FakeUpstream::always(400).await;
        let other = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            up.url, other.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 400);
        assert_eq!(other.hits(), 0, "does not try the next one");
    }

    /// 2 つの認証情報を並べた設定。
    /// 1 経路だけの設定。経路の選択が絡まない試験に使う。
    fn one_credential(url: &str) -> String {
        format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{url}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        )
    }

    fn two_credentials(first: &str, second: &str) -> String {
        format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{first}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "{second}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#
        )
    }

    /// 上限に当たったら次の認証情報を試す。
    ///
    /// 上限はアカウント単位なので、別の認証情報なら通る。
    #[tokio::test]
    async fn rate_limit_falls_back_to_the_next_credential() {
        let limited = FakeUpstream::always(429).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&limited.url, &spare.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert!(body_text(resp.response).await.contains("ok"));
        assert_eq!((limited.hits(), spare.hits()), (1, 1));
    }

    /// 認証が通らない先も次へ回す。
    ///
    /// upstream との認証の話なので、別の認証情報を持つ経路なら通る
    /// (クライアント側の認証は namespace のトークンで別に見ている)。
    #[tokio::test]
    async fn unauthorized_credential_falls_back_to_the_next() {
        let stale = FakeUpstream::always(401).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&stale.url, &spare.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert_eq!((stale.hits(), spare.hits()), (1, 1));
    }

    /// どの認証情報でも断られたら、最後に見た応答をそのまま返す。
    ///
    /// こちらで別の状態に置き換えると、クライアントが次の一手を決める
    /// 手掛かり (`retry-after` など) を失う。
    #[tokio::test]
    async fn the_last_denial_is_returned_when_every_credential_is_denied() {
        let first = FakeUpstream::always(429).await;
        let last = FakeUpstream::start(|_, _| {
            (
                429,
                r#"{"type":"error","error":{"message":"the last one"}}"#.to_owned(),
            )
        })
        .await;
        let gw = gateway(&two_credentials(&first.url, &last.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!((first.hits(), last.hits()), (1, 1), "both are tried");
        assert!(
            body_text(resp.response).await.contains("the last one"),
            "the body of the last denial is returned as-is"
        );
    }

    /// 断られた応答のヘッダは落とさない。
    ///
    /// `retry-after` を消すと、クライアントはいつ再開してよいか分からなくなる。
    /// 状態コードを保ったまま返す意味の中心はここにある (DR-0009)。
    #[tokio::test]
    async fn a_passed_through_denial_keeps_its_retry_after() {
        let first = FakeUpstream::always(429).await;
        let last =
            FakeUpstream::start_with_headers(&[("retry-after", "30")], |_, _| (429, body_for(429)))
                .await;
        let gw = gateway(&two_credentials(&first.url, &last.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!(
            resp.response.headers.get("retry-after"),
            Some("30"),
            "tells when it can resume: {:?}",
            resp.response.headers
        );
    }

    /// 一度断られた経路は、次のリクエストでは飛ばす。
    ///
    /// 上限に当たった認証情報が先頭にいると、印が無い限り**毎回** そこで
    /// 1 往復を捨ててから次へ回ることになる (DR-0009)。
    #[tokio::test]
    async fn a_rate_limited_route_is_skipped_next_time() {
        let limited = FakeUpstream::always(429).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&limited.url, &spare.url)).await;

        for _ in 0..2 {
            let resp = gw
                .forward(
                    &ns(&gw),
                    NS,
                    Ingress {
                        path: "/v1/messages",
                        query: None,
                        shape: RequestShape::Messages,
                    },
                    request(),
                    vec![],
                )
                .await
                .unwrap();
            assert_eq!(resp.response.status, 200);
        }

        assert_eq!(
            (limited.hits(), spare.hits()),
            (1, 2),
            "the second time does not hit the one that hit its limit"
        );
    }

    /// あるモデルで断られても、同じ認証情報の他のモデルは使い続ける。
    ///
    /// 実測 (2026-07-31): 同じアカウントで haiku は 200、fable / opus /
    /// sonnet は 429 という状態が起きる。断られたモデルの都合で認証情報ごと
    /// 締め出すと、使えるはずの経路を自分で閉じることになる。
    #[tokio::test]
    async fn a_denial_for_one_model_does_not_close_the_others() {
        // fable だけ断り、haiku には応じる upstream。
        let picky = FakeUpstream::start(|_, req| {
            if req.contains("m-fable") {
                (429, body_for(429))
            } else {
                (200, body_for(200))
            }
        })
        .await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m-fable", "m-haiku"]

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m-fable", "m-haiku"]

[[ns.default.routing]]
models = ["*"]
routes = ["a", "b"]
"#,
            picky.url, spare.url
        ))
        .await;

        let default_ns = ns(&gw);
        let ask = |model: &str| {
            let body = json!({
                "model": model,
                "max_tokens": 8,
                "messages": [{"role": "user", "content": "hi"}],
                "metadata": {"user_id": r#"{"session_id":"s1"}"#},
            });
            gw.forward(
                &default_ns,
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                vec![],
            )
        };

        for _ in 0..2 {
            assert_eq!(ask("m-fable").await.unwrap().response.status, 200);
        }
        assert_eq!(ask("m-haiku").await.unwrap().response.status, 200);

        assert_eq!(
            (picky.hits(), spare.hits()),
            (2, 2),
            "fable is skipped after one denial, but haiku still tries the same credential"
        );
        assert_eq!(
            preset_of(&gw, "a").availability("m-haiku", now_unix()),
            Availability::Ready,
            "an undenied model gets no mark"
        );
    }

    /// 経路を切り替えたときは、当たった先ごとに 1 通ずつ流れる。
    ///
    /// 5 分を数える相手にとって、意味があるのは**最後に通った先**の時刻。
    /// 断られた分も混ぜて流し、どれを使うかは見る側が status で決める
    /// (DR-0012)。
    #[tokio::test]
    async fn every_upstream_answer_is_announced() {
        let limited = FakeUpstream::always(429).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&limited.url, &spare.url)).await;

        let mut watching = gw.events().subscribe();
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        let first = announced(watching.recv().await.unwrap());
        assert_eq!((first.credential.as_str(), first.status), ("a", 429));

        let second = announced(watching.recv().await.unwrap());
        assert_eq!((second.credential.as_str(), second.status), ("b", 200));
        assert_eq!(second.ns, NS);
        assert_eq!(second.model, "m");
        assert_eq!(second.session_id, None, "no header attached");
    }

    /// event の時刻は upstream へ送り始めた時点を指す。
    #[tokio::test]
    async fn the_event_time_precedes_the_upstream_response_headers() {
        let delayed = FakeUpstream::start_with_delay(
            "application/json",
            &[],
            std::time::Duration::from_millis(1_100),
            |_, _| (200, body_for(200)),
        )
        .await;
        let gw = gateway(&one_credential(&delayed.url)).await;

        let mut watching = gw.events().subscribe();
        let started_ms = crate::credential::time::now_unix_ms();
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        let headers_received_ms = crate::credential::time::now_unix_ms();

        let event = announced(watching.recv().await.unwrap());
        assert!(
            event.ts >= started_ms,
            "the event is not older than the request"
        );
        assert!(
            event.ts < headers_received_ms,
            "the delayed response headers do not determine the event time"
        );
    }

    /// 選定前から締め出されていた経路は upstream へ当てず、実際に答えた経路の
    /// event に理由を同梱する。別 event にすると 1 リクエスト = 1 event の意味が
    /// 崩れるため、選定結果の補足として同じ event に載せる。
    #[tokio::test]
    async fn a_previously_denied_route_is_explained_by_the_forwarded_event() {
        let skipped = FakeUpstream::always(200).await;
        let selected = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&skipped.url, &selected.url)).await;
        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100), now);

        let mut watching = gw.events().subscribe();
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        let event = announced(watching.recv().await.unwrap());
        assert_eq!((event.credential.as_str(), event.status), ("b", 200));
        assert_eq!(
            event.skipped,
            vec![events::Skipped {
                credential: "a".to_owned(),
                reason: Reason::Limited,
            }]
        );
        assert_eq!(
            (skipped.hits(), selected.hits()),
            (0, 1),
            "the excluded route is reported without being contacted"
        );
    }

    /// 自前で返した 429 も、見ている人には 1 通流れる (DR-0014 §8)。
    ///
    /// upstream を叩いていないだけで、クライアントには断りが返っている。
    /// 流さないと、webhook や SSE から「返事が消えた」ように見える。
    #[tokio::test]
    async fn the_self_made_denial_is_announced_too() {
        let far = FakeUpstream::always(200).await;
        let near = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&far.url, &near.url)).await;

        let now = now_unix();
        for route in ["a", "b"] {
            preset_of(&gw, route).deny(window_closed(now + 100), now);
        }

        let mut watching = gw.events().subscribe();
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 429);

        let event = announced(watching.recv().await.unwrap());
        assert_eq!(event.status, 429);
        assert_eq!(event.model, MODEL);
        assert_eq!(event.ns, NS);
        assert_eq!(
            event.credential,
            crate::stats::NO_CREDENTIAL,
            "the gateway itself answered, not any credential"
        );
        assert_eq!(
            (far.hits(), near.hits()),
            (0, 0),
            "the event is published, but upstream is not hit"
        );
    }

    /// 上限のヘッダが載っていれば、窓が開く時刻まで締め出す。
    #[tokio::test]
    async fn the_deadline_comes_from_the_rate_limit_headers() {
        let reset = now_unix() + 3600;
        let limited = FakeUpstream::start_with_headers(
            &[
                ("anthropic-ratelimit-unified-7d-status", "rejected"),
                ("anthropic-ratelimit-unified-7d-reset", &reset.to_string()),
                // 窓が読めるなら、こちらは見ない。
                ("retry-after", "5"),
            ],
            |_, _| (429, body_for(429)),
        )
        .await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&limited.url, &spare.url)).await;

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        assert_eq!(
            preset_of(&gw, "a").availability(MODEL, now_unix()),
            Availability::Denied {
                until: reset + denial::RESET_SLACK,
                reason: Reason::Limited,
            },
            "until just past the window's reopen time"
        );
    }

    /// 期限が過ぎたら、また試す。通ったら印は消える。
    #[tokio::test]
    async fn an_expired_denial_is_tried_again_and_cleared() {
        let recovered = FakeUpstream::always(200).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&recovered.url, &spare.url)).await;

        let past = now_unix() - 1;
        preset_of(&gw, "a").deny(window_closed(past), past);
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        assert_eq!(recovered.hits(), 1, "an expired mark is passed through");
        assert_eq!(spare.hits(), 0);
        assert_eq!(
            preset_of(&gw, "a").availability(MODEL, past - 100),
            Availability::Ready,
            "the mark itself is cleared since it succeeded"
        );
    }

    /// どれも断られているなら、誰にも当てずに開く時刻を返す。
    ///
    /// 開く時刻を知っていながら実リクエストを当てても、429 を貰い直すために
    /// 往復を捨てるだけになる。
    #[tokio::test]
    async fn every_route_denied_is_answered_without_asking() {
        let far = FakeUpstream::always(200).await;
        let near = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&far.url, &near.url)).await;

        let now = now_unix();
        for (route, until) in [("a", now + 1000), ("b", now + 100)] {
            preset_of(&gw, route).deny(window_closed(until), now);
        }

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!(
            resp.response.headers.get("retry-after"),
            Some("100"),
            "tells when the earliest one reopens"
        );
        assert_eq!((far.hits(), near.hits()), (0, 0), "hits neither");
    }

    /// クライアントが低優先度で送ると名乗るヘッダ (DR-0036)。
    fn low_priority() -> Vec<(String, String)> {
        vec![(
            crate::session::LOW_PRIORITY_HEADER.to_owned(),
            "slow".to_owned(),
        )]
    }

    /// 低優先度枠の上流が「待てば通る」と答えるときのヘッダ。
    const SLOT_BUSY: &[(&str, &str)] = &[
        ("anthropic-ratelimit-unified-slow-status", "slot_busy"),
        ("anthropic-ratelimit-unified-slow-retry-after", "20"),
    ];

    async fn forward_headers(
        gw: &Gateway<StaticStore>,
        headers: Vec<(String, String)>,
    ) -> Forwarded {
        gw.forward(
            &ns(gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            headers,
        )
        .await
        .unwrap()
    }

    /// 低優先度の 429 (`slot_busy`) / 529 は、経路を替えず印も付けずに、
    /// 上流のヘッダごとそのまま返す (DR-0036)。替えると、待てば通った 1 本で
    /// 別のアカウントの枠を使う。
    #[tokio::test]
    async fn a_low_priority_wait_answer_is_passed_through_without_switching() {
        for status in [429, 529] {
            let busy =
                FakeUpstream::start_with_headers(SLOT_BUSY, move |_, _| (status, body_for(status)))
                    .await;
            let spare = FakeUpstream::always(200).await;
            let gw = gateway(&two_credentials(&busy.url, &spare.url)).await;

            let resp = forward_headers(&gw, low_priority()).await;

            assert_eq!(resp.response.status, status);
            assert_eq!(resp.route, "a");
            assert_eq!(
                resp.response
                    .headers
                    .get("anthropic-ratelimit-unified-slow-status"),
                Some("slot_busy"),
                "{status}: the client reads this to wait: {:?}",
                resp.response.headers
            );
            assert_eq!(
                resp.response
                    .headers
                    .get("anthropic-ratelimit-unified-slow-retry-after"),
                Some("20")
            );
            assert_eq!(spare.hits(), 0, "{status}: another account is not used");
            assert_eq!(
                preset_of(&gw, "a").availability(MODEL, now_unix()),
                Availability::Ready,
                "{status}: no cooldown is placed"
            );
            assert!(
                busy.requests()[0]
                    .to_ascii_lowercase()
                    .contains("anthropic-usage-limit: slow"),
                "the header itself still reaches the upstream"
            );
        }
    }

    /// 名乗らない 1 本は従来どおり: 同じ 429 / 529 で次の経路へ回り、印が付く。
    #[tokio::test]
    async fn a_normal_request_still_switches_on_the_same_answer() {
        for status in [429, 529] {
            let busy =
                FakeUpstream::start_with_headers(SLOT_BUSY, move |_, _| (status, body_for(status)))
                    .await;
            let spare = FakeUpstream::always(200).await;
            let gw = gateway(&two_credentials(&busy.url, &spare.url)).await;

            let resp = forward_headers(&gw, vec![]).await;

            assert_eq!((resp.response.status, resp.route.as_str()), (200, "b"));
            assert!(
                matches!(
                    preset_of(&gw, "a").availability(MODEL, now_unix()),
                    Availability::Denied { .. }
                ),
                "{status}: the refusing route is held"
            );
        }
    }

    /// 全経路が印で塞がっていても、低優先度の 1 本はこちらで 429 を組まずに
    /// 上流へ当てる。こちらの 429 には待つためのヘッダが無い (DR-0036)。
    /// 印は通常の優先度の記録なので、通っても消さない。
    #[tokio::test]
    async fn a_low_priority_request_reaches_the_upstream_past_every_cooldown() {
        let first = FakeUpstream::start_with_headers(SLOT_BUSY, |_, _| (429, body_for(429))).await;
        let second = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&first.url, &second.url)).await;
        let now = now_unix();
        for route in ["a", "b"] {
            preset_of(&gw, route).deny(window_closed(now + 1000), now);
        }

        let mut watching = gw.events().subscribe();
        let resp = forward_headers(&gw, low_priority()).await;

        assert_eq!(resp.response.status, 429);
        assert_eq!(resp.route, "a", "the upstream answered, not the router");
        assert_eq!(
            resp.response
                .headers
                .get("anthropic-ratelimit-unified-slow-status"),
            Some("slot_busy")
        );
        assert_eq!((first.hits(), second.hits()), (1, 0), "tried in order");
        let event = announced(watching.recv().await.unwrap());
        assert_eq!((event.credential.as_str(), event.status), ("a", 429));
        assert!(event.low_priority);
        assert!(event.skipped.is_empty(), "the tried route is not skipped");

        // 低優先度で通っても、通常の優先度の上限が開いた証拠にはならない。
        let passed = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&passed.url)).await;
        preset_of(&gw, "a").deny(window_closed(now + 1000), now);
        let resp = forward_headers(&gw, low_priority()).await;
        assert_eq!(resp.response.status, 200);
        assert!(
            matches!(
                preset_of(&gw, "a").availability(MODEL, now_unix()),
                Availability::Denied { .. }
            ),
            "the mark stays for normal-priority requests"
        );
    }

    /// 低優先度でも、待っても直らない断り (401) と経路断 (5xx) は次へ回す
    /// (DR-0009 のまま)。
    #[tokio::test]
    async fn a_low_priority_request_still_switches_on_auth_failure_and_outage() {
        for status in [401, 503] {
            let broken = FakeUpstream::always(status).await;
            let spare = FakeUpstream::always(200).await;
            let gw = gateway(&two_credentials(&broken.url, &spare.url)).await;

            let resp = forward_headers(&gw, low_priority()).await;

            assert_eq!(
                (resp.response.status, resp.route.as_str()),
                (200, "b"),
                "{status} moves on"
            );
        }
    }

    /// 低優先度の 1 本は消費の上限 (DR-0019) に掛けない。本人が先の枠を
    /// 前借りすると選んでいる。名乗らない 1 本は従来どおり上限で外れる。
    #[tokio::test]
    async fn a_low_priority_request_is_not_held_by_the_pace_cap() {
        let capped = FakeUpstream::always(200).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = [{{ route = "a", pace_cap = {{ ratio = "100%", step = "1d" }} }}, "b"]
"#,
            capped.url, spare.url
        ))
        .await;
        // 週の窓が開いたばかりで、もう使い切っている。予算は 0。
        const WEEK: u64 = 7 * 24 * 60 * 60;
        let now_ms = crate::credential::time::now_unix_ms();
        let window = quota::Window {
            utilization: Some(1.0),
            ..quota::Window::default()
        }
        .with_reset(Some(now_ms + WEEK as i64 * 1000))
        .with_window_seconds(Some(WEEK));
        preset_of(&gw, "a")
            .restore_quota(quota::Snapshot::new(now_ms, None, Some(window), None).unwrap());

        // 低優先度を先に送る。通った経路は会話に結びつく (affinity) ので、
        // 後に送ると先の 1 本が通った経路から始まる。
        assert_eq!(forward_headers(&gw, low_priority()).await.route, "a");
        assert_eq!(
            forward_headers(&gw, vec![]).await.route,
            "b",
            "a normal request is held even on the route the conversation used"
        );
        assert_eq!((capped.hits(), spare.hits()), (1, 1));
    }

    /// 低優先度の印は知らせの `request` に出る。名乗らない 1 本では欄ごと出ない。
    #[tokio::test]
    async fn the_low_priority_mark_is_announced() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;

        let mut watching = gw.events().subscribe();
        forward_headers(&gw, low_priority()).await;
        forward_headers(&gw, vec![]).await;

        let slow = serde_json::to_value(announced(watching.recv().await.unwrap())).unwrap();
        let normal = serde_json::to_value(announced(watching.recv().await.unwrap())).unwrap();
        assert_eq!(slow["low_priority"], json!(true));
        assert!(normal.get("low_priority").is_none(), "{normal}");
    }

    /// 待っても直らない断り (401 / 403) では締め出さない。
    #[tokio::test]
    async fn an_auth_failure_does_not_start_a_cooldown() {
        for status in [401, 403] {
            let broken = FakeUpstream::always(status).await;
            let spare = FakeUpstream::always(200).await;
            let gw = gateway(&two_credentials(&broken.url, &spare.url)).await;

            gw.forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

            assert_eq!(
                preset_of(&gw, "a").availability(MODEL, now_unix()),
                Availability::Ready,
                "{status} does not clear over time"
            );
        }
    }

    /// 認証情報を要する経路 1 本だけの設定。
    fn oauth_config(url: &str) -> String {
        format!(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{url}"

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#
        )
    }

    /// 認証情報を入れ直したら、間隔を待たずに一覧を取り直す。
    ///
    /// token が失効している間、その経路のモデルは一覧から消える。`login` で
    /// 直しても取り直すまで戻らないので、次の `refresh_secs` (既定 1 時間) を
    /// 待つあいだ failover 先が欠けたままになる。
    #[tokio::test]
    async fn a_credential_update_refreshes_the_catalog_right_away() {
        let up = FakeUpstream::always(200).await;
        let store = StaticStore::new();
        let gw = gateway_with(&oauth_config(&up.url), store.clone()).await;
        assert_eq!(up.listings(), 1, "asked once while starting up");
        up.next_listing().await;

        let watching = async {
            gw.keep_models_fresh_every(
                std::time::Duration::from_millis(10),
                // 間隔での取り直しは起きない長さ。動いたのは更新の検知だけ。
                std::time::Duration::from_secs(3600),
            )
            .await;
        };

        let asked = async {
            // 更新が無いうちは聞きに行かない。
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), up.next_listing())
                    .await
                    .is_err(),
                "an unchanged credential is no reason to ask again"
            );

            store.touch();
            tokio::time::timeout(std::time::Duration::from_secs(5), up.next_listing())
                .await
                .expect("asks again as soon as the credential changes");
        };

        tokio::select! {
            () = watching => unreachable!("the watcher never finishes"),
            () = asked => {}
        }
    }

    /// 更新が無くても、間隔が来れば取り直す。
    ///
    /// 更新の検知を足したせいで、新しいモデルが出たときに拾えなくなっては困る。
    #[tokio::test]
    async fn the_catalog_is_still_refreshed_on_the_interval() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway_with(&oauth_config(&up.url), StaticStore::new()).await;

        let watching = gw.keep_models_fresh_every(
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(20),
        );

        tokio::select! {
            () = watching => unreachable!("the watcher never finishes"),
            asked = tokio::time::timeout(std::time::Duration::from_secs(5), up.next_listing()) => {
                asked.expect("asks again once the interval is up");
            }
        }
    }

    /// 締め出した経路には裏で枠を聞きに行き、開いていれば戻す。
    ///
    /// 枠は宣言されたリセット時刻より早く開くことがある。実リクエストを
    /// 当てない以上、聞きに行かなければ開いたことに気づけない。聞く先は
    /// 専用の口なので、トークンは 1 つも減らない (DR-0007)。
    #[tokio::test]
    async fn a_limited_route_is_probed_in_the_background() {
        const OPEN: &str = r#"{"limits":[{"kind":"weekly_all","percent":12,"is_active":true,
            "resets_at":null,"scope":null}]}"#;
        let reopened = FakeUpstream::start(|_, req| {
            assert!(
                req.starts_with("GET /api/oauth/usage"),
                "only queries quota, no real request is fired: {req}"
            );
            (200, OPEN.to_owned())
        })
        .await;
        let gw = gateway(&oauth_config(&reopened.url)).await;

        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100_000), now);

        let probing = preset_of(&gw, "a")
            .claim_ask(now)
            .expect("the token is available");
        gw.probe_in_background(&CredentialId::new("a"), &preset_of(&gw, "a"), probing)
            .await
            .unwrap();

        assert_eq!(
            preset_of(&gw, "a").availability(MODEL, now),
            Availability::Ready,
            "cleared the mark since it was open"
        );
        assert_eq!(reopened.forwards(), 0, "not a single forward is made");
    }

    /// まだ使い切っていれば、開く時刻を控え直して締め出しを続ける。
    #[tokio::test]
    async fn a_probe_that_is_still_denied_updates_the_deadline() {
        let reset = now_unix() + 7200;
        let iso = format_rfc3339(reset);
        let body = format!(
            r#"{{"limits":[{{"kind":"weekly_all","percent":100,"is_active":true,
               "resets_at":"{iso}","scope":null}}]}}"#
        );
        let still_limited = FakeUpstream::start(move |_, _| (200, body.clone())).await;
        let gw = gateway(&oauth_config(&still_limited.url)).await;

        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100), now);

        let probing = preset_of(&gw, "a")
            .claim_ask(now)
            .expect("the token is available");
        gw.probe_in_background(&CredentialId::new("a"), &preset_of(&gw, "a"), probing)
            .await
            .unwrap();

        assert_eq!(
            preset_of(&gw, "a").availability(MODEL, now),
            Availability::Denied {
                until: reset + denial::RESET_SLACK,
                reason: Reason::Limited,
            },
            "the reopen time is recalculated from the probe result"
        );
    }

    /// モデル別の枠を使い切っていれば、そのモデルだけを締め出す。
    ///
    /// 応答ヘッダにはモデル別の枠が出てこないので、この経路でしか作れない印。
    #[tokio::test]
    async fn a_probe_can_close_a_single_family_of_models() {
        let reset = now_unix() + 7200;
        let iso = format_rfc3339(reset);
        let body = format!(
            r#"{{"limits":[
               {{"kind":"weekly_all","percent":30,"is_active":false,"resets_at":"{iso}","scope":null}},
               {{"kind":"weekly_scoped","percent":100,"is_active":false,"resets_at":"{iso}",
                 "scope":{{"model":{{"id":null,"display_name":"Fable"}}}}}}]}}"#
        );
        let up = FakeUpstream::start(move |_, _| (200, body.clone())).await;
        let gw = gateway(&oauth_config(&up.url)).await;

        let now = now_unix();
        let probing = preset_of(&gw, "a")
            .claim_ask(now)
            .expect("can probe even without a mark");
        gw.probe_in_background(&CredentialId::new("a"), &preset_of(&gw, "a"), probing)
            .await
            .unwrap();

        assert!(
            matches!(
                preset_of(&gw, "a").availability("claude-fable-5", now),
                Availability::Denied { .. }
            ),
            "Fable's quota is exhausted"
        );
        assert_eq!(
            preset_of(&gw, "a").availability("claude-haiku-4-5", now),
            Availability::Ready,
            "other models are not swept in"
        );
    }

    /// 理由を言わない 429 を受けたら、その場で枠を聞きに行く。
    ///
    /// 窓を伴わない 429 からは「60 秒ほど空ける」しか決められない。実測
    /// (2026-08-01) ではこの形の 429 が最も多いので、当て推量のまま置かずに
    /// 専用の口へ聞きに行き、どの枠がいつ開くかで置き換える。
    #[tokio::test]
    async fn a_denial_without_a_reason_is_followed_by_a_question() {
        let vague = FakeUpstream::start(|_, req| {
            if req.starts_with("GET /api/oauth/usage") {
                (
                    200,
                    r#"{"limits":[{"kind":"weekly_all","percent":3,"is_active":false,
                       "resets_at":null,"scope":null}]}"#
                        .to_owned(),
                )
            } else {
                // 上限のヘッダを 1 つも載せない 429。
                (429, body_for(429))
            }
        })
        .await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{}"

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            vague.url, spare.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(
            resp.response.status, 200,
            "the real request goes to the next route"
        );

        // 転送の 1 本と、その後の問い合わせ。
        vague.next_request().await;
        vague.next_request().await;
        assert!(
            vague
                .requests()
                .iter()
                .any(|req| req.starts_with("GET /api/oauth/usage")),
            "probes for the reason it was denied: {:?}",
            vague.requests()
        );
    }

    /// 転送のついでに、締め出している経路へ聞きに行く役を立てる。
    #[tokio::test]
    async fn forwarding_starts_the_probe_for_a_denied_route() {
        let denied = FakeUpstream::always(200).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{}"

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            denied.url, spare.url
        ))
        .await;

        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100_000), now - denial::PROBE_INTERVAL);

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        assert_eq!(spare.hits(), 1, "the real request goes to the undenied one");
        denied.next_request().await;
        assert_eq!(
            denied.hits(),
            1,
            "the denied one is probed in the background"
        );
    }

    /// 枠を聞く口を持たない経路には、様子を聞きに行かない。
    ///
    /// 聞いても今の状態が読めないので、札を取って捨てるより取らない。
    /// 「無い」は型で表されているので、判定に設定の type を見る必要もない。
    #[tokio::test]
    async fn a_route_that_cannot_answer_is_not_probed() {
        let denied = FakeUpstream::always(200).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&denied.url, &spare.url)).await;

        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100_000), now - denial::PROBE_INTERVAL);

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        assert_eq!(denied.hits(), 0, "a relay route is not probed");
        assert!(
            preset_of(&gw, "a").claim_probe(now).is_none(),
            "does not take on the probe role at all, since there is no quota API"
        );
    }

    /// 行き場が無くなったときは、間隔を待たずに聞きに行く。
    ///
    /// 誰も通せないと分かった今が、状態を確かめる価値の最も高い瞬間になる。
    #[tokio::test]
    async fn losing_every_route_asks_right_away() {
        let denied = FakeUpstream::always(200).await;
        let gw = gateway(&oauth_config(&denied.url)).await;

        // 今しがた断られたばかり = 間隔はまったく空いていない。
        let now = now_unix();
        preset_of(&gw, "a").deny(window_closed(now + 100_000), now);

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.status, 429,
            "the real request is not routed there"
        );
        denied.next_request().await;
        assert_eq!(
            denied.hits(),
            1,
            "a single probe fires without waiting out the interval"
        );
    }

    /// 待たせる長さは、様子を聞きに行く間隔で頭を押さえる。
    ///
    /// 宣言されたリセット時刻より早く開くことがあり、その早期回復に気づく
    /// のは裏で聞きに行った時。2 日後と伝えると、気づいた側から見て嘘になる。
    #[tokio::test]
    async fn the_retry_after_is_capped_at_the_probe_interval() {
        let far = FakeUpstream::always(200).await;
        let also_far = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&far.url, &also_far.url)).await;

        let now = now_unix();
        for route in ["a", "b"] {
            preset_of(&gw, route).deny(window_closed(now + 2 * 24 * 3600), now);
        }

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.headers.get("retry-after"),
            Some(denial::PROBE_INTERVAL.to_string().as_str())
        );
    }

    /// 混んでいる (529) 先も次へ回す。
    ///
    /// 混み具合は宛先ごとに付く。ここに並ぶ経路は宛先が分かれている
    /// (Bedrock / Anthropic / 中継) ので、片方が詰まっていても、もう片方は
    /// 空いている (実測 2026-07-29)。
    #[tokio::test]
    async fn an_overloaded_upstream_falls_back_to_the_next() {
        let crowded = FakeUpstream::always(529).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&crowded.url, &spare.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert!(body_text(resp.response).await.contains("ok"));
        assert_eq!((crowded.hits(), spare.hits()), (1, 1));
    }

    /// HTTP 200 でも本文先頭が overloaded なら、1 byte も返す前に次の経路へ回す。
    ///
    /// OpenAI Responses API は一時的な混雑を SSE error で返す。status だけで採用すると
    /// fallback の機会を失うため、provider が最初の event を判定して core へ伝える。
    #[tokio::test]
    async fn a_body_level_overload_falls_back_before_streaming() {
        let crowded = FakeUpstream::start_sse(|_, _| {
            (
                200,
                concat!(
                    "data: {\"type\":\"error\",\"error\":{\"message\":",
                    "\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
                    "data: {\"type\":\"response.failed\",\"response\":{}}\n\n"
                )
                .to_owned(),
            )
        })
        .await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &format!(
                r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
models = ["m"]

[routes.spare]
provider = "anthropic"
url = "{}"
models = ["m"]

[ns.default]
[[ns.default.routing]]
models = ["m"]
routes = ["codex", "spare"]
"#,
                crowded.url, spare.url
            ),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;
        let before = (crowded.hits(), spare.hits());

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert!(body_text(resp.response).await.contains("ok"));
        assert_eq!((crowded.hits() - before.0, spare.hits() - before.1), (1, 1));
        assert!(matches!(
            preset_of(&gw, "codex").availability(MODEL, now_unix()),
            Availability::Denied { .. }
        ));
    }

    /// どの宛先も混んでいたら、最後に見た 529 をそのまま返す。
    ///
    /// 503 に化けさせると「落ちている」という別の事実になり、
    /// クライアントのリトライの判断材料が変わる。
    #[tokio::test]
    async fn every_upstream_overloaded_returns_the_last_529() {
        let first = FakeUpstream::always(529).await;
        let last = FakeUpstream::start(|_, _| {
            (
                529,
                r#"{"type":"error","error":{"message":"the last one"}}"#.to_owned(),
            )
        })
        .await;
        let gw = gateway(&two_credentials(&first.url, &last.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 529);
        assert_eq!((first.hits(), last.hits()), (1, 1), "both are tried");
        assert!(
            body_text(resp.response).await.contains("the last one"),
            "the body of the last one seen is returned as-is"
        );
    }

    /// 経路が 1 本しかなければ、断られた応答をそのまま返す。
    #[tokio::test]
    async fn a_lone_denial_is_returned_as_is() {
        let limited = FakeUpstream::always(429).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            limited.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert!(body_text(resp.response).await.contains("status 429"));
        assert_eq!(limited.hits(), 1, "not resent to the same target");
    }

    /// 経路断の次で断られたら、断られた応答を返す。
    #[tokio::test]
    async fn an_outage_followed_by_a_denial_returns_the_denial() {
        let down = FakeUpstream::always(503).await;
        let limited = FakeUpstream::always(429).await;
        let gw = gateway(&two_credentials(&down.url, &limited.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!((down.hits(), limited.hits()), (1, 1));
    }

    /// 断られた後に経路断が来ても、断られた応答は残る。
    ///
    /// 500 番台は応答を持ち回らないので、上書きされない。
    #[tokio::test]
    async fn a_denial_survives_a_later_outage() {
        let limited = FakeUpstream::always(429).await;
        let down = FakeUpstream::always(503).await;
        let gw = gateway(&two_credentials(&limited.url, &down.url)).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.status, 429,
            "not overwritten by a route denial"
        );
        assert_eq!((limited.hits(), down.hits()), (1, 1));
    }

    /// 全部落ちていたら、どこで何が起きたかを添えて返す。
    #[tokio::test]
    async fn reports_every_attempt_when_all_fail() {
        let a = FakeUpstream::always(503).await;
        let b = FakeUpstream::always(502).await;
        let gw = gateway(&format!(
            r#"
[routes.first]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.second]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["first", "second"]
"#,
            a.url, b.url
        ))
        .await;

        let err = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains('m'), "which model: {msg}");
        assert!(msg.contains('2'), "how many were tried: {msg}");

        let Error::AllUpstreamsFailed { attempts, .. } = err else {
            panic!("should be all routes failed");
        };
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].provider, "first");
        assert!(attempts[0].reason.contains("503"), "{:?}", attempts[0]);
        assert!(attempts[1].reason.contains("502"), "{:?}", attempts[1]);
    }

    /// 一度通った経路を次も先に試す。
    #[tokio::test]
    async fn remembers_the_route_that_worked() {
        let flaky = FakeUpstream::then(503, 200).await;
        let alive = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.flaky]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.alive]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["flaky", "alive"]
"#,
            flaky.url, alive.url
        ))
        .await;

        // 1 回目: flaky が落ちていて alive が通る。
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!((flaky.hits(), alive.hits()), (1, 1));

        // 2 回目: flaky は復帰しているが、通った alive を先に試す。
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(
            (flaky.hits(), alive.hits()),
            (1, 2),
            "a route that succeeded is preferred over one that recovered"
        );
    }

    /// 断られた後に、応答すら返らない失敗が来ても断られた応答は残る。
    ///
    /// 繋がらない先は応答を持たないので、保持しているものを上書きしない。
    #[tokio::test]
    async fn a_denial_survives_an_unreachable_route() {
        let limited = FakeUpstream::always(429).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            limited.url
        ))
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.status, 429,
            "not overwritten by an unreachable target"
        );
        assert!(body_text(resp.response).await.contains("status 429"));
        assert_eq!(limited.hits(), 1);
    }

    /// beta を落として送り直した先で断られたら、そこも次へ回す。
    ///
    /// DR-0003 の送り直しと本 DR の切り替えが重なる地点。
    #[tokio::test]
    async fn a_denial_after_the_beta_retry_falls_back_too() {
        let negotiating = FakeUpstream::start(|n, _| match n {
            1 => (
                400,
                r#"{"type":"error","error":{"message":"invalid beta flag"}}"#.to_owned(),
            ),
            _ => (429, body_for(429)),
        })
        .await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &format!(
                r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{}"

[routes.b]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
                negotiating.url, spare.url
            ),
            StaticStore::new(),
        )
        .await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.status, 200,
            "skips the denied one and the next succeeds"
        );
        assert_eq!(negotiating.forwards(), 2, "resent only once");
        assert_eq!(spare.hits(), 1);
    }

    /// 送り直した先で断られ、他に経路が無ければ、その応答を返す。
    #[tokio::test]
    async fn a_denial_from_the_beta_retry_is_passed_through() {
        let up = FakeUpstream::start(|n, _| match n {
            1 => (
                400,
                r#"{"type":"error","error":{"message":"invalid beta flag"}}"#.to_owned(),
            ),
            _ => (
                429,
                r#"{"type":"error","error":{"message":"after the retry"}}"#.to_owned(),
            ),
        })
        .await;
        let gw = gateway_with(&oauth_config(&up.url), StaticStore::new()).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 429);
        assert_eq!(up.hits(), 2);
        assert!(
            body_text(resp.response).await.contains("after the retry"),
            "the resent side's response is returned"
        );
    }

    /// 断られた経路には貼り付かない。
    ///
    /// 覚えてしまうと、次の転送も上限に当たった先から始めることになる。
    #[tokio::test]
    async fn a_denied_route_is_not_remembered() {
        // 1 本目だけ断り、2 本目からは通る。覚えていれば次に先頭へ来る。
        let limited = FakeUpstream::then(429, 200).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&two_credentials(&limited.url, &spare.url)).await;

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(
            (limited.hits(), spare.hits()),
            (1, 1),
            "denied, then moved on"
        );

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        assert_eq!(
            (limited.hits(), spare.hits()),
            (1, 2),
            "only the successful target is remembered"
        );
    }

    #[tokio::test]
    async fn unknown_model_is_rejected() {
        let gw = gateway(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[[ns.default.routing]]
models = ["known"]
routes = ["a"]
"#,
        )
        .await;
        let err = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({"model": "unknown"}),
                vec![],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown"), "{err}");
    }

    #[tokio::test]
    async fn missing_model_is_rejected() {
        let gw = gateway(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
        )
        .await;
        assert!(
            gw.forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages
                },
                json!({"max_tokens": 1}),
                vec![],
            )
            .await
            .is_err()
        );
    }

    /// 公開する一覧は credential が扱えるものから作る。
    #[tokio::test]
    async fn lists_models_from_credentials() {
        let gw = gateway(
            r#"
[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["z-model", "a-model"]

[ns.default]
"#,
        )
        .await;
        assert_eq!(
            gw.models(&ns(&gw)).await,
            vec!["a-model", "z-model"],
            "sorted by name"
        );
    }

    /// 隠したモデルは一覧にも出ないし、転送もしない。
    #[tokio::test]
    async fn excluded_models_are_hidden() {
        let gw = gateway(
            r#"
[ns.default.filter]
exclude = ["claude-opus-4*"]

[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5", "claude-opus-4-8"]

[ns.default.aliases]
opus = "claude-opus-*"
"#,
        )
        .await;
        assert_eq!(
            gw.models(&ns(&gw)).await,
            vec!["claude-opus-5", "opus"],
            "the hidden 4-8 is absent; opus is an alias"
        );

        let err = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({"model": "claude-opus-4-8"}),
                vec![],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("claude-opus-4-8"), "{err}");
    }

    /// Claude Code 2.1.220 が実際に送る beta の束。
    const CLIENT_BETA: &str = "oauth-2025-04-20,claude-code-20250219,\
advisor-tool-2026-03-01";

    fn beta_header() -> Vec<(String, String)> {
        vec![("anthropic-beta".to_owned(), CLIENT_BETA.to_owned())]
    }

    /// beta が原因の 400 は、フラグを落として 1 回だけ送り直す (DR-0003)。
    ///
    /// 拒否された顔ぶれは認証情報に書き戻す。覚えないと毎回 400 を踏む。
    #[tokio::test]
    async fn rejected_beta_is_dropped_learned_and_retried() {
        let up = FakeUpstream::start(|n, _| match n {
            1 => (
                400,
                r#"{"type":"error","error":{"message":"invalid beta flag"}}"#.to_owned(),
            ),
            _ => (200, body_for(200)),
        })
        .await;
        let store = StaticStore::new();
        let gw = gateway_with(&oauth_config(&up.url), store.clone()).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.response.status, 200,
            "returns the result after dropping and resending"
        );
        assert_eq!(up.hits(), 2, "resent only once");

        let sent = up.requests();
        assert!(
            sent[0].contains("anthropic-beta"),
            "the first attempt is sent as-is: {}",
            sent[0]
        );
        assert!(
            !sent[1].to_lowercase().contains("anthropic-beta"),
            "the second attempt is sent with it dropped: {}",
            sent[1]
        );

        let learned = store.saved();
        for flag in CLIENT_BETA.split(',') {
            assert!(
                learned.ext.denied_beta.contains_key(flag),
                "the name is unknown, so what was sent is remembered: {:?}",
                learned.ext.denied_beta
            );
        }

        // 覚えた分は、同じ工程の次の転送から効く (毎回 400 を踏まない)。
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            beta_header(),
        )
        .await
        .unwrap();
        assert_eq!(up.hits(), 3, "the second time takes only one attempt");
        assert!(
            !up.requests()[2].to_lowercase().contains("anthropic-beta"),
            "a remembered entry is not re-added: {}",
            up.requests()[2]
        );
    }

    /// 覚えたフラグは、次から最初の 1 本目で落ちる。
    #[tokio::test]
    async fn learned_beta_is_dropped_before_sending() {
        let up = FakeUpstream::always(200).await;
        let mut known = valid_credential();
        known
            .ext
            .record_denied_beta(&["advisor-tool-2026-03-01".to_owned()], now_unix());
        let store = StaticStore::holding(known);
        let gw = gateway_with(&oauth_config(&up.url), store).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 200);
        assert_eq!(up.hits(), 1, "avoids hitting the 400 at all");

        let sent = &up.requests()[0];
        assert!(
            sent.contains("oauth-2025-04-20") && sent.contains("claude-code-20250219"),
            "an unrejected entry is kept: {sent}"
        );
        assert!(
            !sent.contains("advisor-tool-2026-03-01"),
            "only the remembered entry is dropped: {sent}"
        );
    }

    /// 記録の期限が切れていたら、また試してみる。
    ///
    /// upstream が対応したときに戻れないと、新機能を取りこぼし続ける。
    #[tokio::test]
    async fn expired_denial_is_tried_again() {
        let up = FakeUpstream::always(200).await;
        let mut stale = valid_credential();
        stale.ext.record_denied_beta(
            &["advisor-tool-2026-03-01".to_owned()],
            now_unix() - 86_400 * 2,
        );
        let store = StaticStore::holding(stale);
        let gw = gateway_with(&oauth_config(&up.url), store).await;

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            beta_header(),
        )
        .await
        .unwrap();

        assert!(
            up.requests()[0].contains("advisor-tool-2026-03-01"),
            "an entry past 24 hours is retried: {}",
            up.requests()[0]
        );
    }

    /// beta と関係ない 400 は、そのままクライアントへ返す。
    #[tokio::test]
    async fn unrelated_client_error_is_not_retried() {
        let up = FakeUpstream::always(400).await;
        let store = StaticStore::new();
        let gw = gateway_with(&oauth_config(&up.url), store.clone()).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();

        assert_eq!(resp.response.status, 400);
        assert!(
            body_text(resp.response).await.contains("status 400"),
            "returned as-is even after the body was read"
        );
        assert_eq!(up.hits(), 1, "not resent");
        assert!(
            store.saved().ext.denied_beta.is_empty(),
            "not remembered when it wasn't beta's fault"
        );
    }

    /// 名指しされた場合は、そのフラグだけを覚える。
    #[tokio::test]
    async fn only_the_named_flag_is_remembered() {
        let up = FakeUpstream::start(|n, _| match n {
            1 => (
                400,
                r#"{"error":{"message":"unsupported beta: advisor-tool-2026-03-01"}}"#.to_owned(),
            ),
            _ => (200, body_for(200)),
        })
        .await;
        let store = StaticStore::new();
        let gw = gateway_with(&oauth_config(&up.url), store.clone()).await;

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 200);

        let learned = store.saved();
        assert_eq!(
            learned.ext.denied_beta.keys().collect::<Vec<_>>(),
            vec!["advisor-tool-2026-03-01"],
            "a passing flag is not caught up in it"
        );
        assert!(
            up.requests()[1].contains("claude-code-20250219"),
            "resent with the rest still attached: {}",
            up.requests()[1]
        );
    }

    /// 覚えた時刻は書き戻したものが読み直せる (往復で欠けない)。
    #[tokio::test]
    async fn learned_denial_survives_a_round_trip() {
        let up = FakeUpstream::start(|n, _| match n {
            1 => (400, r#"{"error":"invalid beta flag"}"#.to_owned()),
            _ => (200, body_for(200)),
        })
        .await;
        let store = StaticStore::new();
        let gw = gateway_with(&oauth_config(&up.url), store.clone()).await;

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            beta_header(),
        )
        .await
        .unwrap();

        let json = serde_json::to_string(&store.saved()).unwrap();
        let reloaded: StoredCredential = serde_json::from_str(&json).unwrap();
        assert_eq!(
            reloaded.ext.denied_beta_at(now_unix()).len(),
            3,
            "still marked for dropping after reload: {json}"
        );
        assert!(
            reloaded
                .ext
                .denied_beta
                .values()
                .all(|t| t == &format_rfc3339(crate::credential::time::parse_rfc3339(t).unwrap())),
            "the time is written as RFC 3339: {json}"
        );
    }

    /// 使っていない credential も名前は出す。
    ///
    /// 消してしまうと「設定にあるが未観測」と「設定に無い」の区別がつかない。
    #[tokio::test]
    async fn usage_report_lists_every_credential() {
        let gw = gateway(
            r#"
[credentials.claude-personal]
type = "claude_oauth"

[routes.claude-personal]
provider = "anthropic"
credential = "claude-personal"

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

[ns.default]
"#,
        )
        .await;

        let report = gw.usage_report(false).await;
        let names: Vec<&str> = report.credentials.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["bedrock", "claude-personal", "cpa"]);

        assert!(report.probe.is_none(), "not fired by default");
        assert!(
            report.credentials.iter().all(|c| c.snapshot.is_none()),
            "unobserved since nothing was forwarded"
        );
        assert!(
            report
                .credentials
                .iter()
                .all(|c| c.support != crate::quota::Support::Observed),
            "an unobtainable state is reflected in the support value"
        );
        assert!(
            report.credentials.iter().all(|c| c.limits.is_none()),
            "no limit since it was never queried"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert!(
            json["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .all(|credential| credential.get("denials").is_none()),
            "credentials without a current denial omit the field entirely"
        );
    }

    /// usage は現在有効な印を失わずに列挙する。経路全体の印は `model` を持たず、
    /// モデル単位の印だけが対象を名乗る。同じ credential に両方が生きられるため、
    /// 単一値へ畳まず配列で出す。
    #[tokio::test]
    async fn usage_report_lists_current_denials_with_their_scope() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;
        let now = now_unix();
        let preset = preset_of(&gw, "a");
        preset.deny(window_closed(now + 300), now);
        preset.deny(
            Denial {
                until: now + 60,
                reason: Reason::Busy,
                scope: Scope::Model("m-fable".to_owned()),
            },
            now,
        );

        let report = gw.usage_report(false).await;
        let entry = report
            .credentials
            .iter()
            .find(|entry| entry.name == "a")
            .unwrap();
        assert_eq!(
            serde_json::to_value(entry).unwrap()["denials"],
            json!([
                {"reason": "limited", "until": (now + 300) * 1000},
                {"reason": "busy", "until": (now + 60) * 1000, "model": "m-fable"},
            ]),
            "締め出しが解ける時刻も Unix ミリ秒で出す"
        );
    }

    /// 組織ごと断られた経路は、期限切れではなく観測した事実として一覧に出る。
    ///
    /// トークンは生きているので refresh の結果は `ok` のまま。原因の推定は
    /// hint に回し、再ログインでは直らないので案内の口 (`login_path`) も出さない。
    #[tokio::test]
    async fn usage_report_names_the_org_refusal() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;
        let now = now_unix();
        preset_of(&gw, "a").deny(
            Denial {
                until: now + crate::denial::ORG_NOT_ALLOWED_COOLDOWN,
                reason: Reason::OrgNotAllowed,
                scope: Scope::Everything,
            },
            now,
        );

        let report = gw.usage_report(false).await;
        let entry = report
            .credentials
            .iter()
            .find(|entry| entry.name == "a")
            .unwrap();
        let auth = entry.auth.as_ref().expect("the state is observed");
        assert_eq!(auth.status, quota::AuthStatus::OrgNotAllowed);
        assert_eq!(
            auth.hint.as_deref(),
            Some(ORG_NOT_ALLOWED_HINT),
            "the cause is a guess, so it rides in the hint rather than the state"
        );
        assert_eq!(
            auth.login_path, None,
            "logging in again does not lift an organization-wide refusal"
        );
    }

    /// 組織ごとの断りで、profile が答える支払いの滞り (実測 2026-11-13 の抜粋)。
    const PAST_DUE_PROFILE: &str = r#"{"organization":{"billing_type":"stripe_subscription",
        "subscription_status":"past_due",
        "payment_auth_hosted_invoice_url":"https://claude.ai/settings/billing?action=pay_overdue_invoice"}}"#;

    /// 組織ごとに断る本文 (実測 2026-11-13、機械向けの符号つき)。
    const ORG_REFUSAL: &str = r#"{"type":"error","error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this organization.","details":{"error_visibility":"user_facing","error_code":"oauth_not_allowed_for_organization"}}}"#;

    /// 組織ごとの締め出しを付け、理由を聞きに行く役を取る。
    fn hold_for_org_refusal<P: CredentialPersistence>(gw: &Gateway<P>, now: i64) -> i64 {
        let until = now + crate::denial::ORG_NOT_ALLOWED_COOLDOWN;
        let preset = preset_of(gw, "a");
        preset.deny(
            Denial {
                until,
                reason: Reason::OrgNotAllowed,
                scope: Scope::Everything,
            },
            now,
        );
        assert!(preset.claim_standing_check(until, now), "first time");
        until
    }

    /// 組織ごと断られたら、profile に理由を聞きに行く。聞くのは締め出し
    /// 1 回につき 1 度で、トークンを使う転送は増やさない。
    #[tokio::test]
    async fn an_org_refusal_asks_the_profile_why() {
        let up = FakeUpstream::start(|_, req| {
            if req.starts_with("GET /api/oauth/profile") {
                (200, PAST_DUE_PROFILE.to_owned())
            } else {
                (403, ORG_REFUSAL.to_owned())
            }
        })
        .await;
        let gw = gateway(&oauth_config(&up.url)).await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 403);
        // 転送の 1 本と、裏で聞きに行く 1 本。
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(5), up.next_request())
                .await
                .expect("the profile is asked in the background");
        }
        let asked = |up: &FakeUpstream| {
            up.requests()
                .iter()
                .filter(|req| req.starts_with("GET /api/oauth/profile"))
                .count()
        };
        assert_eq!(asked(&up), 1);

        // 締め出しの間に届いた次のリクエストは経路に当たらず、聞き直しもしない。
        let _ = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await;
        assert_eq!(up.forwards(), 1, "the held route is not tried again");
        assert_eq!(asked(&up), 1, "asked once per hold");
        let now = now_unix();
        assert_eq!(
            preset_of(&gw, "a").org_not_allowed(now),
            Some(now + crate::denial::ORG_NOT_ALLOWED_COOLDOWN),
            "asking why does not change how long the route is held"
        );
    }

    /// profile が支払いの滞りを答えたら、一覧の `auth` に状態をそのまま出し、
    /// hint は推定から「未払いの請求を払う」対処に替わる。
    #[tokio::test]
    async fn usage_report_names_a_past_due_subscription() {
        let up = FakeUpstream::start(|_, req| {
            assert!(
                req.starts_with("GET /api/oauth/profile"),
                "only the profile is asked: {req}"
            );
            (200, PAST_DUE_PROFILE.to_owned())
        })
        .await;
        let gw = gateway(&oauth_config(&up.url)).await;
        let now = now_unix();
        let until = hold_for_org_refusal(&gw, now);

        gw.check_standing_in_background(&CredentialId::new("a"), &preset_of(&gw, "a"), until)
            .await
            .unwrap();

        let report = gw.usage_report(false).await;
        let entry = report
            .credentials
            .iter()
            .find(|entry| entry.name == "a")
            .unwrap();
        let auth = entry.auth.as_ref().expect("the state is observed");
        assert_eq!(auth.status, quota::AuthStatus::OrgNotAllowed);
        assert_eq!(auth.subscription_status.as_deref(), Some("past_due"));
        let hint = auth.hint.as_deref().unwrap();
        assert!(hint.contains("past due"), "{hint}");
        assert!(
            hint.contains("https://claude.ai/settings/billing?action=pay_overdue_invoice"),
            "{hint}"
        );
        assert_eq!(auth.login_path, None);
        assert_eq!(
            serde_json::to_value(auth).unwrap()["subscription_status"],
            "past_due"
        );
    }

    /// profile が読めなければ、一覧は今までどおり推定の hint だけを出す。
    #[tokio::test]
    async fn usage_report_keeps_the_guess_when_the_profile_cannot_be_read() {
        for (status, body) in [
            (403, ORG_REFUSAL.to_owned()),
            (200, "<html>".to_owned()),
            (200, r#"{"organization":"changed"}"#.to_owned()),
        ] {
            let up = FakeUpstream::start(move |_, _| (status, body.clone())).await;
            let gw = gateway(&oauth_config(&up.url)).await;
            let now = now_unix();
            let until = hold_for_org_refusal(&gw, now);

            gw.check_standing_in_background(&CredentialId::new("a"), &preset_of(&gw, "a"), until)
                .await
                .unwrap();

            let report = gw.usage_report(false).await;
            let auth = report
                .credentials
                .iter()
                .find(|entry| entry.name == "a")
                .and_then(|entry| entry.auth.clone())
                .expect("the state is observed");
            assert_eq!(auth.status, quota::AuthStatus::OrgNotAllowed);
            assert_eq!(auth.subscription_status, None, "{status}");
            assert_eq!(auth.hint.as_deref(), Some(ORG_NOT_ALLOWED_HINT), "{status}");
            assert_eq!(
                preset_of(&gw, "a").org_not_allowed(now),
                Some(until),
                "the hold is untouched"
            );
        }
    }

    /// 転送のついでに読めた枠は、そのまま一覧に出る。
    ///
    /// 観測を持つのは経路だが、外から見える形は変わらない (DR-0007)。
    #[tokio::test]
    async fn usage_report_shows_what_the_route_observed() {
        let reset = now_unix() + 3600;
        let up = FakeUpstream::start_with_headers(
            &[
                ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
                ("anthropic-ratelimit-unified-5h-status", "allowed"),
                ("anthropic-ratelimit-unified-5h-reset", &reset.to_string()),
            ],
            |_, _| (200, body_for(200)),
        )
        .await;
        let gw = gateway(&oauth_config(&up.url)).await;

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();

        let report = gw.usage_report(false).await;
        let entry = &report.credentials[0];
        assert_eq!(entry.support, crate::quota::Support::Observed);
        assert_eq!(
            entry
                .snapshot
                .as_ref()
                .and_then(|s| s.five_hour.as_ref())
                .and_then(|w| w.utilization),
            Some(0.42)
        );
    }

    /// 落とした推移の行を全部読む (日付のファイル順・行の順)。
    fn history_lines(dir: &std::path::Path) -> Vec<serde_json::Value> {
        let mut paths: Vec<_> = std::fs::read_dir(dir.join(quota::history::DIR))
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        paths.sort();
        paths
            .iter()
            .flat_map(|path| {
                std::fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<serde_json::Value>>()
            })
            .collect()
    }

    /// 転送のついでに読めた枠は、推移にも残る (DR-0044)。
    ///
    /// 置き場は `[stats] dir` の下の `usage-history/`。同じ値が続く応答は行に
    /// しないので、2 本流しても起点の 1 行だけ。落とすのは保存の周回 (`save`)。
    #[tokio::test]
    async fn forwarded_headers_are_kept_in_the_usage_history() {
        let dir = tempfile::tempdir().unwrap();
        let reset = now_unix() + 3600;
        let up = FakeUpstream::start_with_headers(
            &[
                ("anthropic-ratelimit-unified-5h-utilization", "0.42"),
                ("anthropic-ratelimit-unified-5h-reset", &reset.to_string()),
            ],
            |_, _| (200, body_for(200)),
        )
        .await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            oauth_config(&up.url)
        ))
        .await;

        for _ in 0..2 {
            gw.forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        }
        assert!(
            history_lines(dir.path()).is_empty(),
            "held until the save cycle"
        );
        gw.save().await;

        let lines = history_lines(dir.path());
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["credential"], "a");
        assert_eq!(lines[0]["source"], "headers");
        assert_eq!(lines[0]["window"], "5h");
        assert_eq!(lines[0]["utilization"], 0.42);
        assert_eq!(lines[0]["change"], "start");
    }

    /// 枠照会 API で聞けたモデル別の枠も、推移に残る (DR-0044)。
    ///
    /// モデル別の枠は応答ヘッダに出ないので、聞きに行った答えを残さないと
    /// その枠の推移はどこにも無い。
    #[tokio::test]
    async fn queried_scoped_limits_are_kept_in_the_usage_history() {
        const LIMITS: &str = r#"{"limits":[
            {"kind":"weekly_all","percent":40,"severity":"normal",
             "resets_at":"2026-08-02T08:59:59Z","scope":null,"is_active":true},
            {"kind":"weekly_scoped","percent":20,"severity":"normal",
             "resets_at":"2026-08-02T08:59:59Z",
             "scope":{"model":{"id":null,"display_name":"Fable"}},"is_active":false}]}"#;
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, req| {
            if req.starts_with("GET /api/oauth/usage") {
                (200, LIMITS.to_owned())
            } else {
                (200, body_for(200))
            }
        })
        .await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            oauth_config(&up.url)
        ))
        .await;

        gw.usage_report(true).await;
        gw.save().await;

        let lines = history_lines(dir.path());
        let scoped = lines
            .iter()
            .find(|line| line["kind"] == "weekly_scoped")
            .unwrap_or_else(|| panic!("the scoped limit is kept: {lines:?}"));
        assert_eq!(scoped["source"], "quota_api");
        assert_eq!(scoped["model"], "Fable");
        assert_eq!(scoped["percent"], 20.0);
        assert!(
            lines.iter().any(|line| line["kind"] == "weekly_all"),
            "{lines:?}"
        );
    }

    // ---------- 枠照会 API の定期照会 (DR-0044 決定 9) ----------
    //
    // モデル別の枠 (Fable の週枠など) は応答ヘッダに出ず、枠照会 API でしか
    // 取れない。推移 (usage-history) にその枠の行を密に残すため、周期ごとに
    // 「前の周期で聞けてから、このプロセスが 1 本でも流した credential」だけに
    // 聞く (kawaz 裁定 2026-11-21)。流した本数は日次集計の器が起動から積んだ
    // 累計で見るので、ここでは転送の代わりに集計へ直に 1 本積んで再現する。
    // 周期の進め方 (失敗が続いた時の空け方) の境界は `quota::poll` の試験が
    // 引いていて、ここでは gateway の配線 (どの credential に何回聞くか、
    // 答えをどこへ流すか、どの失敗を 429 と読むか) を見る。

    /// 定期の照会が返す枠。経路全体の週枠と、モデル別の週枠。
    const POLLED_LIMITS: &str = r#"{"limits":[
        {"kind":"weekly_all","percent":40,"severity":"normal",
         "resets_at":"2099-08-02T08:59:59Z","scope":null,"is_active":true},
        {"kind":"weekly_scoped","percent":20,"severity":"normal",
         "resets_at":"2099-08-02T08:59:59Z",
         "scope":{"model":{"id":null,"display_name":"Fable"}},"is_active":false}]}"#;

    /// 枠照会 API の口に `usage` を、それ以外に 200 を返す upstream。
    async fn quota_upstream(usage: (u16, &'static str)) -> FakeUpstream {
        FakeUpstream::start(move |_, req| {
            if req.starts_with("GET /api/oauth/usage") {
                (usage.0, usage.1.to_owned())
            } else {
                (200, body_for(200))
            }
        })
        .await
    }

    /// 定期の照会の試験に使う設定。credential `a` を経路 `a` と `a2` の 2 本が、
    /// credential `b` を経路 `b` が使う。
    fn polling_config(dir: &std::path::Path, a: &str, b: &str) -> String {
        format!(
            r#"
[stats]
dir = "{}"

[credentials.a]
type = "claude_oauth"

[credentials.b]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{a}"

[routes.a2]
provider = "anthropic"
credential = "a"
url = "{a}"

[routes.b]
provider = "anthropic"
credential = "b"
url = "{b}"

[[ns.default.routing]]
models = ["m"]
routes = ["a", "a2", "b"]
"#,
            dir.display()
        )
    }

    /// その credential で 1 本流したことにする (日次集計の器に積む)。
    fn carried<P: CredentialPersistence>(gw: &Gateway<P>, credential: &str) {
        let mut usage = TokenUsage::default();
        usage.set(TokenKind::input(), 10);
        gw.stats().record(
            now_unix(),
            Some(credential),
            "claude-fable-5",
            RequestOrigin::Main.as_str(),
            &usage,
            None,
        );
    }

    /// 聞くのは、前の周期で聞けてから流した credential だけ。credential ごとに 1 回。
    ///
    /// - 起動から何も流していなければ誰にも聞かない (使っていない credential を
    ///   叩かない。照会しても行に添えるトークンが無い)
    /// - 流した `a` にだけ聞き、流していない `b` には聞かない
    /// - `a` を使う経路が 2 本 (`a` / `a2`) あっても、枠は credential (アカウント)
    ///   のものなので聞くのは 1 回
    /// - 聞けた後は、また流すまで聞かない
    /// - 聞けたモデル別の枠は推移に `quota_api` の行として残る (これが目的)
    #[tokio::test]
    async fn the_poll_asks_only_credentials_that_carried_traffic_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let up_a = quota_upstream((200, POLLED_LIMITS)).await;
        let up_b = quota_upstream((200, POLLED_LIMITS)).await;
        let gw = gateway(&polling_config(dir.path(), &up_a.url, &up_b.url)).await;

        gw.poll_quota().await;
        assert_eq!((up_a.hits(), up_b.hits()), (0, 0), "nothing flowed yet");

        carried(&gw, "a");
        gw.poll_quota().await;
        assert_eq!(
            (up_a.hits(), up_b.hits()),
            (1, 0),
            "only a, and once for its two routes"
        );

        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 1, "nothing flowed since the answer");

        carried(&gw, "a");
        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 2, "new traffic makes it due again");

        gw.save().await;
        let lines = history_lines(dir.path());
        let scoped = lines
            .iter()
            .find(|line| line["kind"] == "weekly_scoped")
            .unwrap_or_else(|| panic!("the scoped limit is kept: {lines:?}"));
        assert_eq!(scoped["credential"], "a");
        assert_eq!(scoped["source"], "quota_api");
        assert!(
            lines.iter().all(|line| line["credential"] == "a"),
            "b was never asked: {lines:?}"
        );
    }

    /// 聞けた答えは経路のスナップショットの穴を埋めるが、締め出しの印は作らない。
    ///
    /// 経路全体の週枠が 100 % と答えても、定期の照会からは締め出さない。印を
    /// 作るのは応答を受けたときと、断られた経路の様子を聞きに行ったときだけ
    /// (DR-0009「利用状況の定期的な取り直しから印を作ることはしない」)。定期の
    /// 照会は推移を密にするためのもので、締め出しの判断の経路を増やさない。
    /// 埋めるのは使える窓を持たない経路だけで、同じ credential の 2 本とも埋まる
    /// (一覧の `snapshot` は経路ごと)。
    #[tokio::test]
    async fn polled_limits_fill_the_snapshot_but_never_deny() {
        const EXHAUSTED: &str = r#"{"limits":[
            {"kind":"weekly_all","percent":100,"severity":"critical",
             "resets_at":"2099-08-02T08:59:59Z","scope":null,"is_active":true}]}"#;
        let dir = tempfile::tempdir().unwrap();
        let up_a = quota_upstream((200, EXHAUSTED)).await;
        let up_b = quota_upstream((200, EXHAUSTED)).await;
        let gw = gateway(&polling_config(dir.path(), &up_a.url, &up_b.url)).await;

        carried(&gw, "a");
        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 1);

        for route in ["a", "a2"] {
            let preset = preset_of(&gw, route);
            let snapshot = preset
                .quota()
                .unwrap_or_else(|| panic!("{route} has no snapshot"));
            assert_eq!(
                snapshot.longest_window().and_then(|w| w.utilization),
                Some(1.0),
                "{route}"
            );
            assert!(
                preset.denials(now_unix()).is_empty(),
                "{route} is not denied by a periodic poll"
            );
        }
    }

    /// 聞けなかった (5xx) 相手には、次の周期でもう一度聞く。
    ///
    /// 流した分の行をまだ取れていないので、その後に流していなくても聞き直す
    /// (best-effort、次の周期で再試行)。
    #[tokio::test]
    async fn a_failed_poll_is_retried_on_the_next_period() {
        let dir = tempfile::tempdir().unwrap();
        let up_a = quota_upstream((500, "{}")).await;
        let up_b = quota_upstream((200, POLLED_LIMITS)).await;
        let gw = gateway(&polling_config(dir.path(), &up_a.url, &up_b.url)).await;

        carried(&gw, "a");
        gw.poll_quota().await;
        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 2, "asked again without new traffic");
    }

    /// 429 (聞きすぎ) を返した相手には 1 時間 (5 分周期で 12 周期) 聞かない。
    ///
    /// 枠照会の口は公開ドキュメントに無く、どれだけ聞いてよいかを upstream が
    /// 言うのは 429 だけ。同じ間隔で聞き直すとまた 429 を貰う。Anthropic の口が
    /// 断りの状態コードを落とさずに返していないと、ここは 5xx と同じ扱いになり
    /// 次の周期で聞き直してしまう。11 周期は黙り、12 周期目に聞き直す。
    #[tokio::test]
    async fn a_rate_limited_poll_waits_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let up_a = quota_upstream((429, "{}")).await;
        let up_b = quota_upstream((200, POLLED_LIMITS)).await;
        let gw = gateway(&polling_config(dir.path(), &up_a.url, &up_b.url)).await;

        carried(&gw, "a");
        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 1);
        for _ in 0..11 {
            carried(&gw, "a");
            gw.poll_quota().await;
        }
        assert_eq!(up_a.hits(), 1, "quiet for the rest of the hour");
        gw.poll_quota().await;
        assert_eq!(up_a.hits(), 2, "asked again an hour later");
    }

    /// 組織ごと断られている credential には聞かない。聞いても同じ断りが返る
    /// だけで、周期ごとに警告が積み上がる (DR-0009)。
    #[tokio::test]
    async fn the_poll_skips_a_credential_refused_for_its_organization() {
        let dir = tempfile::tempdir().unwrap();
        let up_a = quota_upstream((200, POLLED_LIMITS)).await;
        let up_b = quota_upstream((200, POLLED_LIMITS)).await;
        let gw = gateway(&polling_config(dir.path(), &up_a.url, &up_b.url)).await;
        let now = now_unix();
        preset_of(&gw, "a2").deny(
            Denial {
                until: now + 3600,
                reason: Reason::OrgNotAllowed,
                scope: Scope::Everything,
            },
            now,
        );

        carried(&gw, "a");
        gw.poll_quota().await;
        assert_eq!(
            up_a.hits(),
            0,
            "one refused route is enough to know the account is refused"
        );
    }

    /// 周期を `0` にすると、定期の照会は始まらずにすぐ戻る。
    ///
    /// 時計を止めた試験で、戻らなければ (周期を回し続ければ) 上限の 1 日が
    /// 先に来て失敗する。
    #[tokio::test(start_paused = true)]
    async fn a_zero_interval_turns_the_poll_off() {
        let dir = tempfile::tempdir().unwrap();
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\nquota_poll_interval = \"0\"\n{}",
            dir.path().display(),
            oauth_config("http://127.0.0.1:9")
        ))
        .await;

        tokio::time::timeout(
            std::time::Duration::from_secs(24 * 60 * 60),
            gw.keep_polling_quota(),
        )
        .await
        .expect("returns at once when turned off");
    }

    /// 聞きに行くときは、専用の口から枠も取って一覧に載せる。
    ///
    /// モデル別の枠 (fable など) は応答ヘッダに出てこないので、この口を
    /// 通さないと利用状況の一覧からも見えない。
    #[tokio::test]
    async fn usage_report_carries_the_scoped_limits() {
        const LIMITS: &str = r#"{"limits":[
            {"kind":"weekly_all","percent":100,"severity":"critical",
             "resets_at":"2026-08-02T08:59:59Z","scope":null,"is_active":true},
            {"kind":"weekly_scoped","percent":80,"severity":"warning",
             "resets_at":"2026-08-02T08:59:59Z",
             "scope":{"model":{"id":null,"display_name":"Fable"}},"is_active":false}]}"#;

        let up = FakeUpstream::start(|_, req| {
            if req.starts_with("GET /api/oauth/usage") {
                (200, LIMITS.to_owned())
            } else {
                (200, body_for(200))
            }
        })
        .await;
        let gw = gateway(&format!(
            r#"
[credentials.a]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "a"
url = "{}"

[routes.relayed]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["m"]

[ns.default]
"#,
            up.url
        ))
        .await;

        let report = gw.usage_report(true).await;
        let subscription = report
            .credentials
            .iter()
            .find(|c| c.name == "a")
            .expect("present in config");
        let limits = subscription.limits.as_ref().expect("was queried");

        assert_eq!(limits.len(), 2);
        assert_eq!(limits[1].kind, "weekly_scoped");
        assert_eq!(
            limits[1].model.as_deref(),
            Some("Fable"),
            "identifies which model the limit is for"
        );
        assert_eq!(limits[1].percent, 80.0);
        // 聞けた答えは一覧に載るだけでなく、ヘッダの観測が無い経路の印にもなる
        // (= 実リクエストが通る前でも spend_down が判定できる)。
        assert!(
            subscription.snapshot.is_some(),
            "the queried limits stand in for the snapshot until a header is seen"
        );

        let other = report
            .credentials
            .iter()
            .find(|c| c.name == "relayed")
            .expect("present in config");
        assert!(
            other.limits.is_none(),
            "the field is omitted entirely when unqueryable"
        );
    }

    /// 非消費 quota API を持つ経路は、推論 probe が無くても枠を取得する。
    #[tokio::test]
    async fn quota_api_without_a_probe_is_still_queried() {
        let up = FakeUpstream::start(|_, request| {
            if request.starts_with("GET /backend-api/wham/usage") {
                (
                    200,
                    r#"{"rate_limit":{"primary_window":{"used_percent":25,"reset_at":1800001000}}}"#
                        .to_owned(),
                )
            } else {
                (200, r#"{"models":[]}"#.to_owned())
            }
        })
        .await;
        let gw = gateway_with(
            &format!(
                r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
models = ["gpt-5.3-codex"]

[ns.default]
"#,
                up.url
            ),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let report = gw.usage_report(true).await;
        let entry = report
            .credentials
            .iter()
            .find(|entry| entry.name == "codex")
            .unwrap();
        assert_eq!(entry.limits.as_ref().unwrap()[0].percent, 25.0);
        assert_eq!(
            report.probe.unwrap().requests,
            0,
            "does not spend reasoning tokens"
        );
    }

    /// プローブが失敗した credential は理由を載せ、他は返す。
    #[tokio::test]
    async fn a_failing_probe_does_not_take_the_others_down() {
        let gw = gateway(
            r#"
[credentials.nowhere]
type = "claude_oauth"

[routes.nowhere]
provider = "anthropic"
credential = "nowhere"
url = "http://127.0.0.1:9"

[credentials.bedrock]
type = "bedrock_api_key"

[routes.bedrock]
provider = "anthropic"
credential = "bedrock"
url = "https://bedrock.invalid/anthropic"

[ns.default]
"#,
        )
        .await;

        let report = gw.usage_report(true).await;
        let probe = report.probe.expect("a probe record remains");
        assert_eq!(probe.requests, 1, "only one has a queryable quota endpoint");
        assert_eq!(
            probe.model,
            preset_of(&gw, "nowhere")
                .probe_request()
                .expect("a route with a queryable quota")
                .model,
            "what was sent reflects exactly what the route decided"
        );

        let by_name = |name: &str| {
            report
                .credentials
                .iter()
                .find(|c| c.name == name)
                .expect("present in config")
                .clone()
        };
        assert!(
            by_name("nowhere").probe_error.is_some(),
            "includes the reason it was unreachable"
        );
        assert!(
            by_name("bedrock").probe_error.is_none(),
            "a failure is not recorded for a target that was never probed"
        );
    }

    /// `replay` を書いた系列は、送った 1 本がそのまま控えられる (DR-0027)。
    ///
    /// 控えるのは**線に乗った形**。認証だけは持ち回さない — 送り直すときに
    /// 経路が付け直すので、控えに残すと期限の切れた token を抱えることになる。
    #[tokio::test]
    async fn a_replayed_series_keeps_what_went_out() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = gateway(&format!(
            r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[[ns.default.cache]]
models = ["m"]
main = "keepalive"
"#,
            dir.path().display(),
            up.url
        ))
        .await;

        let mut body = request();
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here", "cache_control": {"type": "ephemeral"}}]);
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                vec![
                    (crate::session::SESSION_HEADER.to_owned(), "s1".to_owned()),
                    (
                        "authorization".to_owned(),
                        "Bearer client-secret".to_owned(),
                    ),
                ],
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 200);
        drain(&gw, resp).await;

        let series = keepalive::Series {
            session_id: "s1".to_owned(),
            prefix: events::prefix(&body).unwrap(),
        };
        let kept = keepalive::store::Store::new(dir.path())
            .load(&series)
            .expect("the request was kept for replay");
        assert_eq!(
            kept.body["system"][0]["cache_control"]["ttl"], "1h",
            "what was kept is the form that went out, cache_control and all"
        );
        assert_eq!(kept.route, "a");
        assert!(
            !kept.headers.iter().any(|(name, _)| name == "authorization"),
            "the credential is put back on when it is sent again, so it is not kept"
        );
        assert!(kept.cache_notice.is_some(), "the promise is kept with it");
    }

    /// cache に乗らなかった 1 本は控えない (DR-0027 決定 8)。
    ///
    /// `cache_control` の無い本文は上流で cache に乗らず、usage には読みも
    /// 書きも出ない (`none`)。それを控えて 55 分ごとに送り直しても延びるものは
    /// 無く、全量入力を繰り返し払うだけになる (実測 2026-09-12〜14)。
    #[tokio::test]
    async fn a_request_that_never_touched_the_cache_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        // 読みも書きも 0 = cache を使わなかった 1 本。
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(0, 0))).await;
        let gw = gateway(&format!(
            r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[[ns.default.cache]]
models = ["m"]
main = "keepalive"
"#,
            dir.path().display(),
            up.url
        ))
        .await;

        let mut body = request();
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here"}]);
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())],
            )
            .await
            .unwrap();
        drain(&gw, resp).await;

        let series = keepalive::Series {
            session_id: "s1".to_owned(),
            prefix: events::prefix(&body).unwrap(),
        };
        assert_eq!(
            keepalive::store::Store::new(dir.path()).load(&series),
            None,
            "there was no cache to keep alive"
        );
    }

    /// 控えた 1 本は、`max_tokens` だけを変えて出ていく (DR-0027 決定 1)。
    ///
    /// 素性は `keepalive` で、この 1 本を出したのが人でも subagent でもない
    /// ことが見る側に伝わる。
    #[tokio::test]
    async fn the_replay_goes_out_with_only_max_tokens_changed() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = Arc::new(
            gateway(&format!(
                r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[[ns.default.cache]]
models = ["m"]
main = "keepalive"
"#,
                dir.path().display(),
                up.url
            ))
            .await,
        );

        let mut body = request();
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here"}]);
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())],
            )
            .await
            .unwrap();
        drain(&gw, resp).await;

        let series = keepalive::Series {
            session_id: "s1".to_owned(),
            prefix: events::prefix(&body).unwrap(),
        };
        let kept = keepalive::store::Store::new(dir.path())
            .load(&series)
            .unwrap();
        let mut watching = gw.events().subscribe();
        let before = up.requests().len();

        let outcome = gw.send_keepalive(&kept).await;
        assert!(
            matches!(outcome, keepalive::Outcome::Sent(_)),
            "the replay went through"
        );

        let sent = up.requests();
        assert_eq!(sent.len(), before + 1, "one more request reached upstream");
        let last = &sent[sent.len() - 1];
        assert!(
            last.contains("\"max_tokens\":1"),
            "only max_tokens changed; got {last}"
        );
        assert!(
            last.contains("\"tools\""),
            "the rest of the body went out untouched"
        );

        let event = announced(watching.try_recv().expect("the replay was announced"));
        assert_eq!(event.origin, "keepalive", "it is not a call anyone made");
        assert_eq!(event.session_id.as_deref(), Some("s1"));
        assert_eq!(event.cache_ttl_secs, Some(60 * 60));
    }

    /// 断られた送り直しは、寿命を約束しない (DR-0012)。
    ///
    /// cache を延ばしていないのに `cache_expires_at` を出すと、見る側のリングが
    /// 延びたように見える。
    #[tokio::test]
    async fn a_refused_replay_promises_no_cache_lifetime() {
        let dir = tempfile::tempdir().unwrap();
        let answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let up = FakeUpstream::start({
            let answered = Arc::clone(&answered);
            move |_, _| {
                if answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    (200, body_with_cache(3_000, 0))
                } else {
                    (429, r#"{"type":"error"}"#.to_owned())
                }
            }
        })
        .await;
        let gw = Arc::new(
            gateway(&format!(
                "[stats]\ndir = \"{}\"\n{}",
                dir.path().display(),
                keepalive_config(&up.url)
            ))
            .await,
        );

        let (body, headers) = conversation(json!({}));
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                headers,
            )
            .await
            .unwrap();
        drain(&gw, resp).await;

        let kept = keepalive::store::Store::new(dir.path())
            .load_all()
            .into_iter()
            .next()
            .expect("the conversation is kept");
        let mut watching = gw.events().subscribe();

        let outcome = gw.send_keepalive(&kept).await;
        assert!(matches!(outcome, keepalive::Outcome::Unsent));

        let event = announced(watching.try_recv().expect("the replay was announced"));
        assert_eq!(event.status, 429);
        assert_eq!(event.origin, "keepalive");
        assert_eq!(event.cache_ttl_secs, None);
        assert_eq!(event.cache_expires_at, None);
        assert_eq!(event.cache_notice, None);
    }

    /// 自送信の 1 本も、送った日の欄に素性 `keepalive` で積まれる
    /// (DR-0027 決定 6、DR-0029)。
    ///
    /// 送った時刻は知らせに合わせてミリ秒で持ち回っている (DR-0012)。集計は
    /// 秒で数えるので、直さずに渡すと日付が 5 桁の年へ飛び、その 1 本が
    /// 今日の集計から消えたうえ、置き場に読めない日付のファイルが残る。
    #[tokio::test]
    async fn the_replay_lands_on_the_day_it_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = Arc::new(
            gateway(&format!(
                r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[[ns.default.cache]]
models = ["m"]
main = "keepalive"
"#,
                dir.path().display(),
                up.url
            ))
            .await,
        );

        let mut body = request();
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here"}]);
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())],
            )
            .await
            .unwrap();
        drain(&gw, resp).await;

        let series = keepalive::Series {
            session_id: "s1".to_owned(),
            prefix: events::prefix(&body).unwrap(),
        };
        let kept = keepalive::store::Store::new(dir.path())
            .load(&series)
            .unwrap();
        let outcome = gw.send_keepalive(&kept).await;
        assert!(
            matches!(outcome, keepalive::Outcome::Sent(_)),
            "the replay went through"
        );

        let today = crate::credential::time::local_date(now_unix());
        let days: Vec<String> = gw.stats().in_memory().into_keys().collect();
        assert_eq!(days, vec![today.clone()], "the replay is counted on today");

        // 人が出した 1 本と自送信は、同じモデルの中で素性ごとに分かれる
        // (DR-0029)。混ざると ping の費用を後から引き算できない。
        let by_origin = gw.stats().in_memory()[&today][crate::stats::NO_CREDENTIAL]["m"].clone();
        assert_eq!(
            by_origin[RequestOrigin::Keepalive.as_str()].requests,
            1,
            "the ping is filed on its own"
        );
        assert!(
            by_origin
                .keys()
                .any(|origin| origin != RequestOrigin::Keepalive.as_str()),
            "the forwarded request is not filed as a ping: {:?}",
            by_origin.keys().collect::<Vec<_>>()
        );
    }

    /// 集計の USD は、その行を出した経路の単価で換算する。
    ///
    /// 認証情報を持たない経路 (`-`) の行にも額が出る。答えた経路の名前が
    /// 記録に残らないだけで、そのモデルに値を付けられる経路はいる (DR-0011)。
    #[tokio::test]
    async fn the_stats_report_prices_each_row_through_its_route() {
        let dir = tempfile::tempdir().unwrap();
        let gw = gateway(&format!(
            r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "http://127.0.0.1:9"
models = ["claude-opus-5"]

[ns.default]
"#,
            dir.path().display()
        ))
        .await;

        let now = now_unix();
        let mut usage = TokenUsage::default();
        usage.set(TokenKind::input(), 1_000_000);
        let main = RequestOrigin::Main.as_str();
        gw.stats()
            .record(now, Some("a"), "claude-opus-5", main, &usage, None);
        gw.stats()
            .record(now, None, "claude-opus-5", main, &usage, None);
        // 単価表に無いモデルは、どの経路に聞いても値が付かない。
        gw.stats()
            .record(now, Some("a"), "who-knows", main, &usage, None);

        let report = gw.stats_report(7, now);
        let day = report
            .days
            .values()
            .next()
            .expect("the recorded day's entry is present");

        assert_eq!(day.credentials["a"]["claude-opus-5"].usd, Some(5.0));
        assert_eq!(
            day.credentials[crate::stats::NO_CREDENTIAL]["claude-opus-5"].usd,
            Some(5.0),
            "an ownerless row is still converted by tracing the route from the model"
        );
        assert_eq!(
            day.credentials["a"]["who-knows"].usd, None,
            "does not emit a guessed amount"
        );
        assert_eq!(day.total_usd, Some(10.0), "the sum of only the priced rows");
    }

    /// prompt の長さで単価が変わるモデルでは、積むときに 1 本ずつ長い側かを
    /// 分ける。転送した 1 本も、keepalive の自送信も同じ。
    ///
    /// 日次集計は足した数しか持たないので、どの 1 本がしきい値を超えていたかは
    /// 後から取り戻せない。判定に要る単価は答えた経路の provider が知っている
    /// ので、転送の結果 (`Forwarded::pricing`) と自送信の経路から渡す。渡し損ね
    /// ると、長い 1 本が安い単価で計上される。
    ///
    /// Haiku 5.5 のしきい値は prompt 100,000 トークン。応答の usage は input 10 +
    /// cache read 100,000 = 100,010 で、cache hit が大半でも超えている。
    #[tokio::test]
    async fn a_long_prompt_is_filed_apart_when_forwarded_and_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(100_000, 0))).await;
        let gw = Arc::new(
            gateway(&format!(
                r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["claude-haiku-5-5"]

[[ns.default.routing]]
models = ["claude-haiku-5-5"]
routes = ["a"]

[[ns.default.cache]]
models = ["claude-haiku-5-5"]
main = "keepalive"
"#,
                dir.path().display(),
                up.url
            ))
            .await,
        );

        let mut body = request();
        body["model"] = json!("claude-haiku-5-5");
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here"}]);
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body.clone(),
                vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())],
            )
            .await
            .unwrap();
        assert!(
            forwarded.pricing.is_some(),
            "the route that answered names its price"
        );
        drain(&gw, forwarded).await;

        let series = keepalive::Series {
            session_id: "s1".to_owned(),
            prefix: events::prefix(&body).unwrap(),
        };
        let kept = keepalive::store::Store::new(dir.path())
            .load(&series)
            .unwrap();
        assert!(matches!(
            gw.send_keepalive(&kept).await,
            keepalive::Outcome::Sent(_)
        ));

        let today = crate::credential::time::local_date(now_unix());
        let by_origin =
            gw.stats().in_memory()[&today][crate::stats::NO_CREDENTIAL]["claude-haiku-5-5"].clone();
        assert_eq!(
            by_origin.len(),
            2,
            "{:?}",
            by_origin.keys().collect::<Vec<_>>()
        );
        for (origin, counters) in by_origin.iter() {
            assert_eq!(
                counters.long_context, counters.tokens,
                "{origin}: the whole request is billed at the long-context price"
            );
        }
    }

    /// 短い名前で指定できる。upstream には実際のモデル名で送る。
    #[tokio::test]
    async fn alias_is_resolved_before_forwarding() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["claude-opus-5"]

[ns.default.aliases]
opus = "claude-opus-*"
"#,
            up.url
        ))
        .await;

        assert!(
            gw.models(&ns(&gw)).await.contains(&"opus".to_owned()),
            "the short name appears in the listing too"
        );

        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({"model": "opus"}),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 200);
        assert_eq!(up.hits(), 1);
    }

    fn status_route(url: &str) -> String {
        format!(
            r#"
[routes.route]
provider = "anthropic"
url = "{url}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["route"]
"#
        )
    }

    /// 401/403/429 と gateway が fallback 用に扱う 5xx は upstream service failure ではない。
    /// status observer は 529・transport・admission busy だけを failing とする。
    #[tokio::test]
    async fn ordinary_denials_and_synthetic_server_errors_do_not_mark_status_failing() {
        for code in [401, 403, 429, 500, 502, 503, 504] {
            let upstream = FakeUpstream::always(code).await;
            let gw = gateway(&status_route(&upstream.url)).await;
            let _ = gw
                .forward(
                    &ns(&gw),
                    NS,
                    Ingress {
                        path: "/v1/messages",
                        query: None,
                        shape: RequestShape::Messages,
                    },
                    request(),
                    vec![],
                )
                .await;
            let report = gw.status_report(false).await;
            assert_ne!(
                report.services[0].observed.state,
                crate::status::ObservedState::Failing,
                "{code} must not imply an upstream outage"
            );
        }
    }

    /// そのまま返す 4xx も upstream から届いた応答なので、到達できたことは数える。
    #[tokio::test]
    async fn an_adopted_client_error_still_counts_as_reachable() {
        let upstream = FakeUpstream::always(400).await;
        let gw = gateway(&status_route(&upstream.url)).await;
        let resp = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(resp.response.status, 400);
        assert_eq!(
            gw.status_report(false).await.services[0].observed.state,
            crate::status::ObservedState::Reachable
        );
    }

    /// 529 は failing を作るが、後続 2xx は同じ route の最新観測として reachable へ戻す。
    #[tokio::test]
    async fn a_success_after_529_restores_the_gateway_status() {
        let upstream = FakeUpstream::then(529, 200).await;
        let gw = gateway(&status_route(&upstream.url)).await;
        let first = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(first.response.status, 529);
        assert_eq!(
            gw.status_report(false).await.services[0].observed.state,
            crate::status::ObservedState::Failing
        );
        // 529 で付いた一時 deny を解除し、同じ route の upstream 回復を模擬する。
        preset_of(&gw, "route").allow(MODEL);
        let second = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(second.response.status, 200);
        assert_eq!(
            gw.status_report(false).await.services[0].observed.state,
            crate::status::ObservedState::Reachable
        );
    }

    /// 529 で起動する公式 status refresh は背景処理であり、status source が応答を保留しても LLM response を止めない。
    #[tokio::test]
    async fn a_529_response_does_not_wait_for_the_status_refresh() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let status_address = listener.local_addr().unwrap();
        let status_arrived = Arc::new(tokio::sync::Semaphore::new(0));
        let bell = status_arrived.clone();
        tokio::spawn(async move {
            loop {
                let Ok((_stream, _)) = listener.accept().await else {
                    break;
                };
                bell.add_permits(1);
                // stream を task の終了まで保持し、refresh を確実に in-flight にする。
                std::future::pending::<()>().await;
            }
        });
        let upstream = FakeUpstream::always(529).await;
        // localhost fixture は production の HTTPS-only config validation 対象外。
        // Gateway 自体を構築し、observer の非待機契約だけを隔離して測る。
        let config: Config = toml::from_str(&format!(
            r#"
[status]
request_timeout = "5s"
failure_refresh_cooldown = "60s"
[status.sources.provider]
type = "statuspage_v2"
summary_url = "http://{status_address}/summary"
incidents_url = "http://{status_address}/incidents"
page_url = "http://{status_address}/"
[routes.route]
provider = "anthropic"
url = "{}"
status_source = "provider"
models = ["m"]
[[ns.default.routing]]
models = ["m"]
routes = ["route"]
"#,
            upstream.url
        ))
        .unwrap();
        let gw = Gateway::new(&config, StaticStore::new()).unwrap();
        gw.refresh_models().await;

        let response = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            gw.forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            ),
        )
        .await
        .expect("the LLM response must not wait for the five-second status timeout")
        .unwrap();
        assert_eq!(response.response.status, 529);
        status_arrived.acquire().await.unwrap().forget();
    }

    /// reset より後に report を作る場合だけ expired。境界時刻そのものはまだ期限切れではない。
    #[test]
    fn usage_windows_expire_strictly_after_reset() {
        let snapshot = |reset| {
            quota::Snapshot::new(
                90,
                Some(quota::Window::default().with_reset(Some(reset))),
                None,
                None,
            )
            .expect("a reset-bearing window forms a snapshot")
        };
        for (reset, expected) in [(101, false), (100, false), (99, true)] {
            let mut value = snapshot(reset);
            mark_expired_windows(&mut value, 100);
            assert_eq!(value.five_hour.unwrap().expired, expected, "reset={reset}");
        }
    }

    /// Web 再認可が必要な Claude credential だけに、credential ID を安全な path segment として案内する。
    #[test]
    fn login_path_is_only_added_for_relogin_required_claude_credentials() {
        let auth = |status| {
            Some(crate::quota::AuthState {
                status,
                reason: None,
                subscription_status: None,
                hint: None,
                login_path: None,
                observed_at: 100_000,
            })
        };

        let mut relogin = auth(crate::quota::AuthStatus::ReloginRequired);
        add_login_path(&mut relogin, true, "name/with space");
        assert_eq!(
            relogin.unwrap().login_path.as_deref(),
            Some("/llm-gateway/login/name%2Fwith%20space/start")
        );

        let mut ok = auth(crate::quota::AuthStatus::Ok);
        add_login_path(&mut ok, true, "web");
        assert_eq!(ok.unwrap().login_path, None);

        let mut codex = auth(crate::quota::AuthStatus::ReloginRequired);
        add_login_path(&mut codex, false, "local");
        assert_eq!(codex.unwrap().login_path, None);
    }

    fn login_gateway() -> Gateway<StaticStore> {
        let config: Config = toml::from_str(
            r#"
[credentials.web]
type = "claude_oauth"
[credentials.local]
type = "codex_oauth"
"#,
        )
        .unwrap();
        Gateway::new(&config, StaticStore::new()).unwrap()
    }

    /// Web login state は指定 credential とだけ結び付き、1 回取り出したら再利用できない。
    #[test]
    fn web_login_state_is_bound_and_single_use() {
        let gateway = login_gateway();
        let authorization = oauth::begin_web();
        let state = authorization.state().to_owned();
        gateway
            .begin_web_login("web", "claude_oauth", authorization, 100)
            .unwrap();
        assert!(gateway.take_web_login("other", Some(&state), 101).is_err());
        assert!(
            gateway.take_web_login("web", Some(&state), 101).is_err(),
            "mismatch also consumes the state"
        );
    }

    /// 10 分は有効だが、その境界に達した session は期限切れとして拒否する。
    #[test]
    fn web_login_expires_after_ten_minutes() {
        let gateway = login_gateway();
        let authorization = oauth::begin_web();
        let state = authorization.state().to_owned();
        gateway
            .begin_web_login("web", "claude_oauth", authorization, 100)
            .unwrap();
        assert!(gateway.take_web_login("web", Some(&state), 700).is_err());
    }

    /// state を持たない貼り付けは、その credential に残る現行 session を使う。
    #[test]
    fn raw_code_uses_the_current_session_for_the_credential() {
        let gateway = login_gateway();
        gateway
            .begin_web_login("web", "claude_oauth", oauth::begin_web(), 100)
            .unwrap();
        assert!(gateway.take_web_login("web", None, 101).is_ok());
    }

    /// 送る本文で、prompt cache のブレークポイントに書いてある ttl。
    ///
    /// 生の要求 (ヘッダ + 本文) から本文だけを起こして読む。
    fn sent_ttls(request: &str) -> Vec<Option<String>> {
        let body = request.split("\r\n\r\n").nth(1).expect("a body was sent");
        let body: Value = serde_json::from_str(body).expect("valid JSON was sent");
        let mut found = Vec::new();
        crate::cache::visit(&mut body.clone(), &mut |holder| {
            if let Some(control) = holder.get("cache_control") {
                found.push(
                    control
                        .get("ttl")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
            }
        });
        found
    }

    /// ブレークポイントを 2 つ持つ、メインの会話からの 1 本。
    fn caching_request(model: &str, user_id: &str) -> Value {
        json!({
            "model": model,
            "max_tokens": 8,
            "system": [{"type": "text", "text": "head", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}},
            ]}],
            "metadata": {"user_id": user_id},
        })
    }

    const MAIN: &str = r#"{"session_id":"s1"}"#;
    const SUB: &str = r#"{"session_id":"s2","parent_session_id":"s1"}"#;

    /// 設定した戦略が、upstream へ送る本文に効く (DR-0024 §1)。
    #[tokio::test]
    async fn the_configured_strategy_reaches_the_upstream_body() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
{}
[[ns.default.cache]]
models = ["m"]
main = "1h"
sub = "none"
"#,
            one_credential(&up.url)
        ))
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                caching_request(MODEL, MAIN),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.cache_strategy, Some(CacheStrategy::OneHour));
        assert_eq!(
            sent_ttls(&up.requests()[0]),
            vec![Some("1h".to_owned()); 2],
            "every breakpoint carries the hour the namespace asked for"
        );
    }

    /// サブエージェントには sub 側の戦略が効く。呼び出し元は本文から読む。
    #[tokio::test]
    async fn a_subagent_gets_the_strategy_written_for_it() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
{}
[[ns.default.cache]]
models = ["m"]
main = "1h"
sub = "none"
"#,
            one_credential(&up.url)
        ))
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                caching_request(MODEL, SUB),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.cache_strategy, Some(CacheStrategy::None));
        assert!(
            sent_ttls(&up.requests()[0]).is_empty(),
            "no breakpoint is left to carry a ttl"
        );
    }

    /// 照合は上から順で、最初に当たった規則だけが効く。
    #[tokio::test]
    async fn the_first_matching_cache_rule_wins() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
{}
[[ns.default.cache]]
models = ["m"]
main = "5m"

[[ns.default.cache]]
models = ["*"]
main = "1h"
"#,
            one_credential(&up.url)
        ))
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({
                    "model": MODEL,
                    "max_tokens": 8,
                    "system": [{"type": "text", "text": "head",
                        "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
                    "messages": [{"role": "user", "content": "hi"}],
                    "metadata": {"user_id": MAIN},
                }),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.cache_strategy, Some(CacheStrategy::FiveMinutes));
        assert_eq!(
            sent_ttls(&up.requests()[0]),
            vec![None],
            "the later catch-all rule never gets a say"
        );
    }

    /// 照合するのは短い名前を解決した後のモデル名。
    #[tokio::test]
    async fn cache_rules_match_the_resolved_model_name() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["claude-opus-5"]

[ns.default.aliases]
opus = "claude-opus-*"

[[ns.default.cache]]
models = ["claude-opus-*"]
main = "1h"
"#,
            up.url
        ))
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                caching_request("opus", MAIN),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.cache_strategy, Some(CacheStrategy::OneHour));
        assert_eq!(sent_ttls(&up.requests()[0]), vec![Some("1h".to_owned()); 2]);
    }

    /// 設定を書いていない namespace では、本文はそのまま流れる。
    #[tokio::test]
    async fn a_namespace_without_cache_rules_forwards_the_body_as_it_came() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;
        let sending = caching_request(MODEL, MAIN);

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                sending.clone(),
                vec![],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.cache_strategy, None);
        let sent = up.requests()[0]
            .split("\r\n\r\n")
            .nth(1)
            .expect("a body was sent")
            .to_owned();
        assert_eq!(
            serde_json::from_str::<Value>(&sent).unwrap(),
            sending,
            "the request is passed through untouched"
        );
    }

    /// `keepalive` を効かせた namespace 1 つ。
    fn keepalive_config(url: &str) -> String {
        format!(
            r#"
{}
[[ns.default.cache]]
models = ["m"]
main = "keepalive"
keepalive_horizon = "8h"
"#,
            one_credential(url)
        )
    }

    /// 会話の本流からの 1 本 (道具を持ち、会話と系列を名乗る)。
    fn conversation(extra: Value) -> (Value, Vec<(String, String)>) {
        let mut body = json!({
            "model": MODEL,
            "max_tokens": 8,
            "system": [{
                "type": "text",
                "text": "x-anthropic-billing-header: cc_version=2.0.1; cc_entrypoint=cli;",
                "cache_control": {"type": "ephemeral"},
            }],
            "tools": [{"name": "Bash"}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "metadata": {"user_id": MAIN},
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                body[key] = value.clone();
            }
        }
        let headers = vec![(session::SESSION_HEADER.to_owned(), "s-1".to_owned())];
        (body, headers)
    }

    /// 転送の知らせが出るまで待って、その 1 件を返す。
    async fn forwarding(watching: &mut events::Watching) -> events::Event {
        loop {
            match watching.recv().await.unwrap() {
                events::Notice::Request(event) => return *event,
                events::Notice::Response(_)
                | events::Notice::CacheExpired(_)
                | events::Notice::Passthrough(_) => continue,
            }
        }
    }

    /// 断られた試行は寿命を約束しない (DR-0012)。
    ///
    /// 断られた 1 本には延ばす cache が無く、控えも置かれない (DR-0027 決定 8)。
    /// 約束を載せると、取り消す `cache_expired` も出ないので見る側に残り続ける。
    #[tokio::test]
    async fn a_refused_attempt_promises_no_cache_lifetime() {
        let first = FakeUpstream::always(429).await;
        let last = FakeUpstream::always(529).await;
        let gw = gateway(&format!(
            "{}\n[[ns.default.cache]]\nmodels = [\"m\"]\nmain = \"keepalive\"\nkeepalive_horizon = \"8h\"\n",
            two_credentials(&first.url, &last.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                headers,
            )
            .await
            .unwrap();
        drain(&gw, forwarded).await;

        for status in [429, 529] {
            let event = forwarding(&mut watching).await;
            assert_eq!(event.status, status);
            assert_eq!(event.origin, "main", "the attempt is still reported");
            assert_eq!(event.cache_ttl_secs, None);
            assert_eq!(event.cache_expires_at, None);
            assert_eq!(event.cache_notice, None);
            assert_eq!(event.cache_since, None);
            assert_eq!(event.cache_until, None);
            assert_eq!(event.next_keepalive_at, None);
        }
    }

    /// 1 本目が断られて 2 本目が通ったなら、約束するのは通った 1 本だけ。
    #[tokio::test]
    async fn only_the_accepted_attempt_of_a_fallback_promises_a_lifetime() {
        let first = FakeUpstream::always(429).await;
        let last = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = gateway(&format!(
            "{}\n[[ns.default.cache]]\nmodels = [\"m\"]\nmain = \"keepalive\"\nkeepalive_horizon = \"8h\"\n",
            two_credentials(&first.url, &last.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                headers,
            )
            .await
            .unwrap();
        drain(&gw, forwarded).await;

        let refused = forwarding(&mut watching).await;
        assert_eq!(refused.status, 429);
        assert_eq!(refused.cache_expires_at, None);
        assert_eq!(refused.cache_notice, None);
        assert_eq!(refused.cache_until, None);

        let accepted = forwarding(&mut watching).await;
        assert_eq!(accepted.status, 200);
        assert_eq!(accepted.cache_expires_at, Some(accepted.ts + 3600 * 1_000));
        assert!(accepted.cache_notice.is_some());
        assert!(accepted.cache_until.is_some());
    }

    /// 知らせは、送り直しの連鎖を載せる (DR-0012)。
    ///
    /// 見る側 (ccmsg) が描くリングは `cache_expires_at` の 1 時間で終わるが、
    /// 控えの付いている系列は実際にはその先まで生きる。**1 本目から**出す —
    /// 控えを置くのは応答を読み切った後 (DR-0027 決定 8) だが、連鎖の見立ては
    /// 送る時点の値 (この 1 本の時刻・期間・単価) だけで決まる。乗らなかった
    /// ときは `cache_expired` が名指しで取り消す。
    #[tokio::test]
    async fn a_kept_conversation_reports_how_far_the_chain_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            keepalive_config(&up.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let send = async |gw: &Gateway<StaticStore>| {
            let (body, headers) = conversation(json!({}));
            let forwarded = gw
                .forward(
                    &ns(gw),
                    NS,
                    Ingress {
                        path: "/v1/messages",
                        query: None,
                        shape: RequestShape::Messages,
                    },
                    body,
                    headers,
                )
                .await
                .unwrap();
            drain(gw, forwarded).await;
        };

        send(&gw).await;
        let forwarded = forwarding(&mut watching).await;
        // 送り直しは 55 分の格子に乗るので、時刻はすべて起点からの整数倍で
        // 決まる。欄ごとに時計を読み直すと、ここに端数が乗る (実測)。
        let refresh = 55 * 60 * 1_000;
        let lifetime = 60 * 60 * 1_000;
        let since = forwarded.cache_since.expect("the chain has a start");
        assert_eq!(
            since, forwarded.ts,
            "the chain starts at this very request, to the millisecond"
        );
        assert_eq!(forwarded.cache_count, Some(0), "nothing has been sent yet");
        assert_eq!(
            forwarded.next_keepalive_at,
            Some(since + refresh),
            "the first replay follows exactly 55 minutes later"
        );
        // 8 時間の期間なら、最後の 1 本は 9 本目 (55 分刻みで期間を跨いだ 1 本
        // = 8 時間 15 分後)。そこから 1 時間が、この系列の cache の終わり。
        assert_eq!(forwarded.cache_until_count, Some(9));
        assert_eq!(forwarded.cache_until, Some(since + 9 * refresh + lifetime));
        assert!(
            forwarded.cache_expires_at.unwrap() < forwarded.cache_until.unwrap(),
            "and it reaches past the hour this one request buys"
        );

        // 分岐点は単価から出る。この試験の経路は単価を知らないので出ない。
        assert_eq!(forwarded.cache_breakeven_count, None);
        assert_eq!(forwarded.cache_breakeven_until, None);

        // 寿命を約束した 1 本には名前が付く (DR-0012)。取り消しはこれを指す。
        let promised = forwarded.cache_notice.expect("the promise has a name");
        assert!(!promised.is_empty());

        // 次の 1 本は別の約束になる。名前を使い回すと、古い約束の取り消しが
        // 新しい寿命まで消してしまう。
        send(&gw).await;
        let next = forwarding(&mut watching).await;
        assert_ne!(
            next.cache_notice,
            Some(promised),
            "each promise gets its own name"
        );
        assert_eq!(
            next.cache_since,
            Some(next.ts),
            "and a real request always starts the chain over"
        );
    }

    /// 乗るものが無かった 1 本は、出した約束をその場で取り消す
    /// (DR-0027 決定 8、DR-0012)。
    ///
    /// 連鎖の見立ては送る前に出るので、`none` で終わった 1 本にも「この先
    /// 8 時間繋ぐ」と言った知らせが既に流れている。控えないだけで黙ると、
    /// 見る側はその見立てを描き続ける。
    #[tokio::test]
    async fn a_request_that_lands_on_nothing_withdraws_what_it_promised() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(0, 0))).await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            keepalive_config(&up.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                headers,
            )
            .await
            .unwrap();
        drain(&gw, forwarded).await;

        let promised = forwarding(&mut watching)
            .await
            .cache_notice
            .expect("the request promised a lifetime");

        let withdrawn = loop {
            match watching.try_recv().expect("the promise was withdrawn") {
                events::Notice::CacheExpired(expired) => break expired,
                _ => continue,
            }
        };
        assert_eq!(
            withdrawn.of, promised,
            "it withdraws the promise this request made"
        );
        assert_eq!(withdrawn.session_id, "s-1");
        assert!(
            keepalive::store::Store::new(dir.path())
                .load_all()
                .is_empty(),
            "and nothing is kept to send again"
        );
    }

    /// 単価の分かるモデルでは、損益分岐点も添える (DR-0024 §3)。
    #[tokio::test]
    async fn a_priced_model_also_reports_the_break_even() {
        let dir = tempfile::tempdir().unwrap();
        let priced = "claude-opus-5";
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = gateway(&format!(
            r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["{priced}"]

[[ns.default.routing]]
models = ["{priced}"]
routes = ["a"]

[[ns.default.cache]]
models = ["{priced}"]
main = "keepalive"
keepalive_horizon = "8h"
"#,
            dir.path().display(),
            up.url
        ))
        .await;
        let mut watching = gw.events().subscribe();

        for _ in 0..2 {
            let (body, headers) = conversation(json!({"model": priced}));
            let forwarded = gw
                .forward(
                    &ns(&gw),
                    NS,
                    Ingress {
                        path: "/v1/messages",
                        query: None,
                        shape: RequestShape::Messages,
                    },
                    body,
                    headers,
                )
                .await
                .unwrap();
            drain(&gw, forwarded).await;
        }

        // 1 時間 write は input の 2 倍、read は input の 1/10 (5.0 と 0.5)
        // なので、作り直し 1 回ぶんは送り直し 20 回。
        forwarding(&mut watching).await;
        let forwarded = forwarding(&mut watching).await;
        let since = forwarded.cache_since.expect("the chain has a start");
        assert_eq!(forwarded.cache_breakeven_count, Some(20));
        assert_eq!(
            forwarded.cache_breakeven_until,
            Some(since + 20 * 55 * 60 * 1_000 + 60 * 60 * 1_000)
        );
        assert!(
            forwarded.cache_until.unwrap() < forwarded.cache_breakeven_until.unwrap(),
            "an 8 hour horizon stops well short of the break-even"
        );
    }

    /// 継ぎ足さない戦略では、継ぎ足せる終わりも無い。
    #[tokio::test]
    async fn a_conversation_nobody_keeps_alive_reports_no_end() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
{}
[webhook]
base_url = "http://127.0.0.1:9/notify"

[[ns.default.cache]]
models = ["m"]
main = "1h"
"#,
            one_credential(&up.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            body,
            headers,
        )
        .await
        .unwrap();

        let forwarded = forwarding(&mut watching).await;
        assert_eq!(forwarded.cache_ttl_secs, Some(3600), "an hour is written");
        assert_eq!(forwarded.cache_until, None, "but nothing will extend it");
        assert_eq!(forwarded.cache_since, None);
        assert_eq!(forwarded.cache_count, None);
        assert_eq!(forwarded.next_keepalive_at, None);
    }

    /// 道具を持たない 1 本 (分類器など) は控えない。
    ///
    /// 本流とは別のプレフィックスで走るので、そこを送り直しても延ばしたい
    /// cache は延びない (DR-0024 §2 の横断条件)。
    #[tokio::test]
    async fn a_classifier_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::start(|_, _| (200, body_with_cache(3_000, 0))).await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            keepalive_config(&up.url)
        ))
        .await;

        let (mut body, headers) = conversation(json!({}));
        body.as_object_mut().unwrap().remove("tools");
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                headers,
            )
            .await
            .unwrap();
        drain(&gw, forwarded).await;

        assert!(
            keepalive::store::Store::new(dir.path())
                .load_all()
                .is_empty(),
            "a side request does not become the body that is sent again"
        );
    }

    /// 知らせは、出した側とこの 1 本が残す cache の寿命を載せる (DR-0012)。
    #[tokio::test]
    async fn the_event_says_who_asked_and_how_long_the_cache_lives() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
{}
[[ns.default.cache]]
models = ["m"]
main = "1h"
sub = "5m"
"#,
            one_credential(&up.url)
        ))
        .await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            body,
            headers.clone(),
        )
        .await
        .unwrap();
        let event = announced(watching.recv().await.unwrap());
        assert_eq!(event.origin, "main");
        assert_eq!(event.cache_ttl_secs, Some(3600));
        assert_eq!(event.cache_expires_at, Some(event.ts + 3600 * 1_000));

        let (mut sub, headers) = conversation(json!({}));
        sub["metadata"] = json!({"user_id": SUB});
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            sub,
            headers,
        )
        .await
        .unwrap();
        let event = announced(watching.recv().await.unwrap());
        assert_eq!(event.origin, "sub");
        assert_eq!(
            event.cache_ttl_secs,
            Some(300),
            "the subagent's own strategy decides its own life"
        );
    }

    /// 設定を書いていない namespace では、クライアントの本文が寿命を決める。
    #[tokio::test]
    async fn an_untouched_body_still_reports_what_it_leaves_behind() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&one_credential(&up.url)).await;
        let mut watching = gw.events().subscribe();

        let (body, headers) = conversation(json!({}));
        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            body,
            headers,
        )
        .await
        .unwrap();
        let event = announced(watching.recv().await.unwrap());
        assert_eq!(
            event.cache_ttl_secs,
            Some(300),
            "the client wrote a breakpoint without a ttl"
        );

        gw.forward(
            &ns(&gw),
            NS,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            request(),
            vec![],
        )
        .await
        .unwrap();
        let event = announced(watching.recv().await.unwrap());
        assert_eq!(
            event.cache_ttl_secs, None,
            "a body with no breakpoint leaves nothing behind"
        );
    }

    /// 1 回きりの呼び出し (`claude -p`) は sub 側の戦略に乗り、控えもしない。
    ///
    /// 会話として続かないので、続きを当て込んで cache を長く持っても報われない。
    #[tokio::test]
    async fn a_one_shot_call_is_not_treated_as_the_main_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let up = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            "[stats]\ndir = \"{}\"\n{}",
            dir.path().display(),
            keepalive_config(&up.url)
        ))
        .await;

        let (mut oneshot, headers) = conversation(json!({}));
        oneshot["system"] = json!([{
            "type": "text",
            "text": "x-anthropic-billing-header: cc_version=2.0.1; cc_entrypoint=sdk-cli;",
            "cache_control": {"type": "ephemeral"},
        }]);
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                oneshot,
                headers,
            )
            .await
            .unwrap();

        assert_eq!(forwarded.origin, "oneshot");
        assert_eq!(
            forwarded.cache_strategy,
            Some(CacheStrategy::Passthrough),
            "the sub side is the default, and keepalive cannot be written there"
        );
        assert_eq!(
            sent_ttls(&up.requests()[0]),
            vec![None],
            "the body is forwarded as it came"
        );

        assert!(
            keepalive::store::Store::new(dir.path())
                .load_all()
                .is_empty(),
            "a call that does not continue is not kept"
        );
    }

    // ---------------------------------------------------------------------
    // Responses 形式の受け口 (DR-0025)
    // ---------------------------------------------------------------------

    /// codex CLI が送る形の 1 本。model 以外は触られないことを確かめる素材。
    fn responses_request() -> Value {
        json!({
            "model": "sol",
            "instructions": "You are Codex.",
            "input": [{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],
            "tools": [{"type":"function","name":"shell","parameters":{"type":"object"}}],
            "include": ["reasoning.encrypted_content"],
            "store": false,
            "stream": true,
        })
    }

    /// codex 経路と、同じモデルを持つ Anthropic 経路を並べた設定。
    ///
    /// 「Responses 形式では openai 経路しか選ばれない」を、経路が 1 本しか
    /// 無い状態ではなく**候補が並んでいる状態**で確かめるため。
    fn responses_config(codex_url: &str, spare_url: &str) -> String {
        format!(
            r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "{codex_url}/backend-api/codex"
models = ["m"]

[routes.spare]
provider = "anthropic"
url = "{spare_url}"
models = ["m"]

[ns.default]
[ns.default.aliases]
sol = "m"

[[ns.default.routing]]
models = ["m"]
routes = ["spare", "codex"]
"#
        )
    }

    /// Responses SSE を返す upstream。無変換で流れることを本文の型で確かめる。
    async fn responses_upstream() -> FakeUpstream {
        FakeUpstream::start_sse(|_, _| {
            (
                200,
                concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
                    "\"usage\":{\"input_tokens\":11,\"output_tokens\":5,",
                    "\"input_tokens_details\":{\"cached_tokens\":4},",
                    "\"output_tokens_details\":{\"reasoning_tokens\":3}}}}\n\n",
                )
                .to_owned(),
            )
        })
        .await
    }

    /// 上流へ届いた本文を JSON として読む。
    fn sent_body(raw: &str) -> Value {
        let (_, body) = raw.split_once("\r\n\r\n").expect("headers end");
        serde_json::from_str(body).expect("a JSON body")
    }

    /// 一時ダンプの系列 1 つと、受けた 1 本 (DR-0038)。
    struct DumpRig {
        dumps: Arc<crate::dump::Dumps>,
        dump_id: String,
        dir: std::path::PathBuf,
        capture: Arc<crate::dump::Capture>,
    }

    impl DumpRig {
        /// 系列を止めて、書き手が書き終えた `index.jsonl` を読む。
        fn events(&self) -> Vec<Value> {
            self.dumps.stop("u", &self.dump_id, now_unix_ms()).unwrap();
            std::fs::read_to_string(self.dir.join("index.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        /// 試行 `attempt` の response の本文 (止めた後で読む)。
        fn response(&self, attempt: u64) -> String {
            self.read(&format!(".{attempt}.response.body"))
        }

        /// 試行 `attempt` の response のメタ json (止めた後で読む)。
        fn response_meta(&self, attempt: u64) -> Value {
            serde_json::from_str(&self.read(&format!(".{attempt}.response.json"))).unwrap()
        }

        fn read(&self, suffix: &str) -> String {
            let name = std::fs::read_dir(&self.dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .find(|name| name.ends_with(suffix))
                .expect("a response file");
            std::fs::read_to_string(self.dir.join(name)).unwrap()
        }
    }

    /// 置き場は試験ごとの一時ディレクトリ。
    fn dump_capture(dir: &std::path::Path) -> DumpRig {
        let dumps = Arc::new(crate::dump::Dumps::new(dir));
        let now = now_unix_ms();
        let started = dumps
            .start(
                &crate::dump::Start {
                    unit: "u",
                    ns: NS,
                    ..crate::dump::Start::default()
                },
                &crate::config::DumpConfig {
                    fs_min_free: 0,
                    ..crate::config::DumpConfig::default()
                },
                now,
            )
            .unwrap();
        let capture = dumps
            .capture_head(|| crate::dump::RequestHead {
                ns: NS.to_owned(),
                seq: 1,
                received_at: now,
                method: "POST".to_owned(),
                path: "/v1/messages".to_owned(),
                headers: Vec::new(),
            })
            .unwrap();
        capture.body(crate::dump::RequestBody {
            body_end_at: now,
            body: bytes::Bytes::from_static(b"{}"),
            error: None,
            stream: false,
            model: Some("m".to_owned()),
        });
        DumpRig {
            dumps,
            dump_id: started.dump_id,
            dir: std::path::PathBuf::from(started.dump_dir),
            capture,
        }
    }

    /// 書いた `upstream_headers` の status を、試行の順に。
    fn upstream_statuses(events: &[Value]) -> Vec<(u64, u64)> {
        events
            .iter()
            .filter(|e| e["event"] == "upstream_headers")
            .map(|e| {
                (
                    e["attempt"].as_u64().unwrap(),
                    e["status"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    fn adopted(events: &[Value]) -> Value {
        events
            .iter()
            .find(|e| e["event"] == "response_headers_sent")
            .expect("response_headers_sent")["adopted"]
            .clone()
    }

    /// 一時ダンプの response は、Wire が通訳して gateway が JSON に集め直す前の、
    /// upstream が返した Responses API の SSE そのもの (DR-0038 決定 7・10)。
    #[tokio::test]
    async fn a_dump_keeps_the_upstream_bytes_before_they_are_translated_and_collected() {
        let codex = responses_upstream().await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &responses_config(&codex.url, &spare.url)
                .replace(r#"routes = ["spare", "codex"]"#, r#"routes = ["codex"]"#),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
                Some(&rig.capture),
            )
            .await
            .unwrap();

        assert_eq!(forwarded.route, "codex");
        assert_eq!(
            forwarded.response.headers.get("content-type"),
            Some("application/json"),
            "the client asked without stream, so it gets one JSON"
        );
        let answered = body_text(forwarded.response).await;
        assert!(answered.starts_with('{'), "{answered}");
        rig.events();
        let dumped = rig.response(1);
        assert!(
            dumped.starts_with("data: {\"type\":\"response.created\""),
            "{dumped}"
        );
        assert!(dumped.contains("response.completed"), "{dumped}");
    }

    /// 交渉で落とした beta は、試行ごとの `request_rewrites` に送った値と理由で
    /// 載る。覚えていた分は 1 本目から `learned`、この 1 本の 400 で責めた分は
    /// 送り直しの試行で `retry` (DR-0038 決定 7、DR-0003)。
    #[tokio::test]
    async fn a_dump_names_the_dropped_beta_flags_and_why() {
        let up = FakeUpstream::start(|n, _| match n {
            1 => (
                400,
                r#"{"type":"error","error":{"message":"unsupported beta: oauth-2025-04-20"}}"#
                    .to_owned(),
            ),
            _ => (200, body_for(200)),
        })
        .await;
        let mut known = valid_credential();
        known
            .ext
            .record_denied_beta(&["advisor-tool-2026-03-01".to_owned()], now_unix());
        let gw = gateway_with(&oauth_config(&up.url), StaticStore::holding(known)).await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
                Some(&rig.capture),
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 200);
        rig.events();

        assert_eq!(
            rig.response_meta(1)["request_rewrites"]["headers"],
            json!([{
                "op": "set",
                "name": "anthropic-beta",
                "value": "oauth-2025-04-20,claude-code-20250219",
            }])
        );
        assert_eq!(
            rig.response_meta(1)["request_rewrites"]["beta_dropped"],
            json!([{"flag": "advisor-tool-2026-03-01", "reason": "learned"}])
        );
        assert_eq!(
            rig.response_meta(2)["request_rewrites"]["headers"],
            json!([{
                "op": "set",
                "name": "anthropic-beta",
                "value": "claude-code-20250219",
            }])
        );
        assert_eq!(
            rig.response_meta(2)["request_rewrites"]["beta_dropped"],
            json!([
                {"flag": "oauth-2025-04-20", "reason": "retry"},
                {"flag": "advisor-tool-2026-03-01", "reason": "learned"},
            ]),
            "in the order the client sent them"
        );
    }

    /// 何も落とさなかった試行には、ヘッダの書き換えも `beta_dropped` も載らない。
    #[tokio::test]
    async fn a_dump_without_dropped_beta_has_no_header_rewrites() {
        let up = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &oauth_config(&up.url),
            StaticStore::holding(valid_credential()),
        )
        .await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                beta_header(),
                Some(&rig.capture),
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 200);
        rig.events();

        let rewrites = &rig.response_meta(1)["request_rewrites"];
        assert!(rewrites.is_object(), "the field is written: {rewrites}");
        assert!(rewrites.get("headers").is_none(), "{rewrites}");
        assert!(rewrites.get("beta_dropped").is_none(), "{rewrites}");
    }

    /// 先に断った経路の応答 (429) を持ったまま次の経路を試し、そちらの 503 を本文を
    /// 読まずに捨てて 429 を返しても、試行は両方行に並び、429 の本文はその試行の
    /// ファイルに残る。`adopted` は 429 を返した試行 (DR-0038、reference `model`)。
    #[tokio::test]
    async fn a_dump_keeps_every_attempt_and_names_the_one_returned() {
        let limited = FakeUpstream::start(|_, _| {
            (
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
                    .to_owned(),
            )
        })
        .await;
        let down = FakeUpstream::start(|_, _| (503, "upstream is down".to_owned())).await;
        let gw = gateway(&two_credentials(&limited.url, &down.url)).await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
                Some(&rig.capture),
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 429);
        let returned = body_text(forwarded.response).await;
        assert!(returned.contains("slow down"), "{returned}");
        rig.capture.headers_sent();

        let events = rig.events();
        assert_eq!(adopted(&events), 1);
        assert_eq!(upstream_statuses(&events), [(1, 429), (2, 503)]);
        assert!(rig.response(1).contains("slow down"));
    }

    /// 同じ経路を 2 度並べた設定でも、`adopted` は経路名からの推定ではなく実際に
    /// 返した送信の番号。1 度目の 429 を持ったまま 2 度目の 503 を捨てて 429 を
    /// 返したら `adopted: 1` で、返した status と試行 1 の status が揃う。
    #[tokio::test]
    async fn a_dump_adopts_the_attempt_actually_returned_even_on_a_repeated_route() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting = Arc::clone(&calls);
        let flaky = FakeUpstream::start(move |_, _| {
            match counting.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => (
                    429,
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
                        .to_owned(),
                ),
                _ => (503, "upstream is down".to_owned()),
            }
        })
        .await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "a"]
"#,
            flaky.url
        ))
        .await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
                Some(&rig.capture),
            )
            .await
            .unwrap();
        let status = forwarded.response.status;
        let returned = body_text(forwarded.response).await;
        rig.capture.headers_sent();

        let events = rig.events();
        assert_eq!(status, 429, "{returned}");
        assert_eq!(
            upstream_statuses(&events),
            [(1, 429), (2, 503)],
            "both sends reached the upstream"
        );
        assert_eq!(adopted(&events), 1);
    }

    /// upstream の断りを gateway のエラー本文に差し替えて返しても、ダンプに残るのは
    /// upstream が返した本文 (DR-0038 決定 7)。
    #[tokio::test]
    async fn a_dump_keeps_the_upstream_denial_the_gateway_replaced() {
        let crowded = FakeUpstream::start_sse(|_, _| {
            (
                200,
                concat!(
                    "data: {\"type\":\"error\",\"error\":{\"message\":",
                    "\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
                    "data: {\"type\":\"response.failed\",\"response\":{}}\n\n"
                )
                .to_owned(),
            )
        })
        .await;
        let gw = gateway_with(
            &format!(
                r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
models = ["m"]

[ns.default]
[[ns.default.routing]]
models = ["m"]
routes = ["codex"]
"#,
                crowded.url
            ),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;
        let stats = tempfile::tempdir().unwrap();
        let rig = dump_capture(stats.path());

        let forwarded = gw
            .forward_dumping(
                None,
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
                Some(&rig.capture),
            )
            .await
            .unwrap();

        let answered = body_text(forwarded.response).await;
        assert!(answered.contains("\"type\":\"error\""), "{answered}");
        assert!(!answered.contains("response.failed"), "{answered}");
        rig.events();
        let dumped = rig.response(1);
        assert!(dumped.contains("response.failed"), "{dumped}");
        assert!(dumped.contains("currently overloaded"), "{dumped}");
    }

    /// Responses 形式の本文は、model 欄の解決を除いてそのまま上流へ届く。
    ///
    /// 変換を挟まないことが第一段の全部なので、送った欄がひとつでも消えて
    /// いたら (あるいは `store` のように勝手に書き換わっていたら) 失敗させる。
    #[tokio::test]
    async fn a_responses_body_reaches_the_upstream_untouched() {
        let codex = responses_upstream().await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &responses_config(&codex.url, &spare.url),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/responses",
                    query: None,
                    shape: RequestShape::Responses,
                },
                responses_request(),
                vec![("authorization".to_owned(), "Bearer client-dummy".to_owned())],
            )
            .await
            .unwrap();

        assert_eq!(
            forwarded.route, "codex",
            "only the openai route can carry it"
        );
        assert_eq!(spare.hits(), 0, "the Messages route is never tried");

        // 一覧の問い合わせ (discovery) も同じ相手に届くので、転送だけを拾う。
        let requests = codex.requests();
        let sent = requests
            .iter()
            .find(|req| req.starts_with("POST "))
            .expect("the forwarded request");
        assert!(
            sent.starts_with("POST /backend-api/codex/responses"),
            "{sent}"
        );
        let mut expected = responses_request();
        // 短い名前だけが実名へ解決される。
        expected["model"] = json!("m");
        assert_eq!(sent_body(sent), expected);

        // クライアントの Bearer は落ち、gateway の OAuth に差し替わる。
        let lowered = sent.to_lowercase();
        assert!(lowered.contains("authorization: bearer tok"), "{sent}");
        assert!(!lowered.contains("client-dummy"), "{sent}");
        assert!(lowered.contains("chatgpt-account-id: acc-1"), "{sent}");
    }

    /// 応答は通訳せず、上流の Responses SSE がそのまま返る。
    #[tokio::test]
    async fn a_responses_answer_is_streamed_without_translation() {
        let codex = responses_upstream().await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &responses_config(&codex.url, &spare.url),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/responses",
                    query: None,
                    shape: RequestShape::Responses,
                },
                responses_request(),
                vec![],
            )
            .await
            .unwrap();

        // 消費したトークンの読み方は、通訳の有無で変わらない。
        let usage = forwarded.usage.expect("the openai route reads its usage");
        let body = body_text(forwarded.response).await;
        assert!(body.contains("\"type\":\"response.completed\""), "{body}");
        assert!(
            !body.contains("message_stop"),
            "the Messages dialect never appears: {body}"
        );

        let counted = {
            let mut usage = usage;
            usage.observe(body.as_bytes());
            usage.finish().usage.expect("usage on the completed event")
        };
        assert_eq!(counted.get(&TokenKind::input()), Some(11));
        assert_eq!(counted.get(&TokenKind::output()), Some(5));
        assert_eq!(counted.get(&TokenKind::input_cache_read()), Some(4));
        assert_eq!(counted.get(&TokenKind::output_reasoning()), Some(3));
    }

    /// Responses 形式を運べる経路が無いモデルは、モデル不明とは別の断りにする。
    ///
    /// 同じモデルが Messages 形式でなら通るので、「経路が無い」で片付けると
    /// 受け口を変えれば済む話だと気づけない。
    #[tokio::test]
    async fn a_model_without_an_openai_route_refuses_the_responses_shape() {
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[credentials.claude]
type = "claude_oauth"

[routes.spare]
provider = "anthropic"
credential = "claude"
url = "{}"
models = ["m"]

[ns.default]
[[ns.default.routing]]
models = ["m"]
routes = ["spare"]
"#,
            spare.url
        ))
        .await;

        let error = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/responses",
                    query: None,
                    shape: RequestShape::Responses,
                },
                json!({"model": "m", "input": []}),
                vec![],
            )
            .await
            .unwrap_err();

        assert!(
            matches!(&error, Error::UnsupportedRequestShape { model, shape }
                if model == "m" && *shape == "responses"),
            "{error:?}"
        );
        assert_eq!(
            spare.hits(),
            0,
            "nothing is sent to a route that cannot carry it"
        );
        assert!(error.to_string().contains("responses"), "{error}");
    }

    /// 本文を経路の形式へ変換できないなら、次の経路は試さず、経路の不調とも数えない。
    ///
    /// 同じ本文はどの経路へ送っても同じところで変換に失敗する。切り替えると
    /// 全経路で同じ失敗を重ねて「全経路に届かなかった」に化け、本文の問題だと
    /// 読めなくなる。
    #[tokio::test]
    async fn an_untranslatable_request_is_returned_without_switching_routes() {
        let first = responses_upstream().await;
        let second = responses_upstream().await;
        let gw = gateway_with(
            &format!(
                r#"
[credentials.codex]
type = "codex_oauth"

[routes.first]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
models = ["m"]

[routes.second]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
models = ["m"]

[ns.default]
[[ns.default.routing]]
models = ["m"]
routes = ["first", "second"]
"#,
                first.url, second.url
            ),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let error = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                json!({
                    "model": "m",
                    "max_tokens": 16,
                    "messages": [{"role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": "x",
                        "content": [{"type": "document"}],
                    }]}],
                }),
                vec![],
            )
            .await
            .unwrap_err();

        assert!(
            matches!(&error, Error::UntranslatableRequest(_)),
            "{error:?}"
        );
        for upstream in [&first, &second] {
            assert!(
                !upstream
                    .requests()
                    .iter()
                    .any(|req| req.starts_with("POST ")),
                "nothing is forwarded"
            );
        }
        let report = gw.status_report(false).await;
        for service in &report.services {
            assert_ne!(
                service.observed.state,
                crate::status::ObservedState::Failing,
                "{} is not blamed for the request body",
                service.name
            );
        }
    }

    /// Responses 形式の 1 本は `origin: "codex"` として流れ、cache 戦略を持たない。
    #[tokio::test]
    async fn a_responses_request_is_announced_as_codex() {
        let codex = responses_upstream().await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &responses_config(&codex.url, &spare.url),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;
        let mut watching = gw.events().subscribe();

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/responses",
                    query: None,
                    shape: RequestShape::Responses,
                },
                responses_request(),
                vec![("session-id".to_owned(), "codex-1".to_owned())],
            )
            .await
            .unwrap();

        assert_eq!(forwarded.origin, "codex");
        assert_eq!(
            forwarded.cache_strategy, None,
            "no cache rule is written for this model, so nothing is applied"
        );
        let event = announced(watching.recv().await.unwrap());
        assert_eq!(event.origin, "codex");
        assert_eq!(event.model, "m");
        assert_eq!(event.status, 200);
    }

    /// Messages 形式の 1 本は、openai 経路へ通訳して送っても出した側を読む。
    ///
    /// 出した側は入力の形の属性で、送り先の経路の属性ではない。Claude Code の
    /// サブエージェントが gpt-* を名指ししても `sub` のまま流れる。
    #[tokio::test]
    async fn a_messages_request_sent_to_an_openai_route_keeps_its_origin() {
        let codex = responses_upstream().await;
        let gw = gateway_with(
            r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "URL/backend-api/codex"
models = ["gpt-6-sol"]

[ns.default]
[[ns.default.routing]]
models = ["gpt-6-sol"]
routes = ["codex"]
"#
            .replace("URL", &codex.url)
            .as_str(),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;
        let mut watching = gw.events().subscribe();

        for (user_id, expected) in [(MAIN, "main"), (SUB, "sub")] {
            let (mut body, headers) = conversation(json!({}));
            body["model"] = json!("gpt-6-sol");
            body["tools"] = json!([{"name": "Bash", "input_schema": {"type": "object"}}]);
            body["metadata"] = json!({"user_id": user_id});
            let forwarded = gw
                .forward(
                    &ns(&gw),
                    NS,
                    Ingress {
                        path: "/v1/messages",
                        query: None,
                        shape: RequestShape::Messages,
                    },
                    body,
                    headers,
                )
                .await
                .unwrap();
            assert_eq!(forwarded.route, "codex");
            assert_eq!(forwarded.origin, expected);
            let event = announced(watching.recv().await.unwrap());
            assert_eq!(event.origin, expected);
        }
    }

    /// `safeguards` を運べない openai 経路では、落としたことが会話・agent・モデル・
    /// 経路の分かる警告と、知らせの `safeguards_dropped` に出る。結果は作らない。
    /// 素通しの anthropic 経路へ同じ本文を送っても、どちらも出ない。
    #[test]
    fn a_route_that_drops_safeguards_says_so_in_the_log_and_the_event() {
        let mut events = Vec::new();
        let logs = crate::test_log::logs_of(|| async {
            let codex = responses_upstream().await;
            let anthropic = FakeUpstream::always(200).await;
            let gw = gateway_with(
                &r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "CODEX/backend-api/codex"
models = ["gpt-6-sol"]

[routes.relay]
provider = "anthropic"
url = "RELAY"
models = ["m"]

[ns.default]
[[ns.default.routing]]
models = ["gpt-6-sol"]
routes = ["codex"]
[[ns.default.routing]]
models = ["m"]
routes = ["relay"]
"#
                .replace("CODEX", &codex.url)
                .replace("RELAY", &anthropic.url),
                StaticStore::holding(valid_codex_credential()),
            )
            .await;
            let mut watching = gw.events().subscribe();

            for model in ["gpt-6-sol", "m"] {
                let (mut body, mut headers) = conversation(json!({}));
                body["model"] = json!(model);
                body["tools"] = json!([{"name": "Bash", "input_schema": {"type": "object"}}]);
                body["safeguards"] = json!([{"type": "dangerous_tool_use"}]);
                headers.push((session::AGENT_HEADER.to_owned(), "agent-7".to_owned()));
                let forwarded = forward_with(&gw, NS, body, headers).await;
                assert_eq!(forwarded.response.status, 200, "{model}");
                events.push(announced(watching.recv().await.unwrap()));
            }

            // 一覧の問い合わせ (discovery) も同じ相手に届くので、転送だけを拾う。
            let posted = |upstream: &FakeUpstream| {
                upstream
                    .requests()
                    .into_iter()
                    .find(|req| req.starts_with("POST "))
                    .expect("the forwarded request")
            };
            assert!(
                sent_body(&posted(&codex)).get("safeguards").is_none(),
                "the Responses API has no such field"
            );
            assert_eq!(
                sent_body(&posted(&anthropic))["safeguards"],
                json!([{"type": "dangerous_tool_use"}]),
                "the passthrough route carries it"
            );
        });

        let (dropped, carried) = (&events[0], &events[1]);
        assert_eq!(dropped.credential, "codex");
        assert!(dropped.safeguards_dropped);
        assert_eq!(dropped.agent_id.as_deref(), Some("agent-7"));
        assert_eq!(carried.credential, "relay");
        assert!(!carried.safeguards_dropped);
        assert_eq!(carried.agent_id.as_deref(), Some("agent-7"));
        let carried_json = serde_json::to_value(carried).unwrap();
        assert!(
            carried_json.get("safeguards_dropped").is_none(),
            "{carried_json}"
        );
        let dropped_json = serde_json::to_value(dropped).unwrap();
        assert_eq!(dropped_json["safeguards_dropped"], json!(true));
        assert_eq!(dropped_json["agent_id"], json!("agent-7"));

        let warned: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("dropping `safeguards`"))
            .collect();
        assert_eq!(warned.len(), 1, "{logs}");
        for part in [
            "WARN",
            "model=gpt-6-sol",
            "route=\"codex\"",
            "session=\"s-1\"",
            "agent=\"agent-7\"",
            "\"safeguards\"",
        ] {
            assert!(warned[0].contains(part), "{part}: {}", warned[0]);
        }
        assert!(
            !logs.contains("dropping request fields"),
            "one line per request, the safeguards one: {logs}"
        );
    }

    /// 他の欄だけを落とした 1 本は、落とした欄の一覧で 1 行警告する。印は付けない。
    #[test]
    fn other_dropped_fields_are_warned_once_without_the_safeguards_mark() {
        let mut events = Vec::new();
        let logs = crate::test_log::logs_of(|| async {
            let codex = responses_upstream().await;
            let gw = gateway_with(
                &r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "CODEX/backend-api/codex"
models = ["gpt-6-sol"]

[ns.default]
[[ns.default.routing]]
models = ["gpt-6-sol"]
routes = ["codex"]
"#
                .replace("CODEX", &codex.url),
                StaticStore::holding(valid_codex_credential()),
            )
            .await;
            let mut watching = gw.events().subscribe();
            let (mut body, headers) = conversation(json!({}));
            body["model"] = json!("gpt-6-sol");
            body["tools"] = json!([{"name": "Bash", "input_schema": {"type": "object"}}]);
            body["context_management"] = json!({"edits": []});
            assert_eq!(
                forward_with(&gw, NS, body, headers).await.response.status,
                200
            );
            events.push(announced(watching.recv().await.unwrap()));
        });

        assert!(!events[0].safeguards_dropped);
        assert_eq!(events[0].agent_id, None, "main names no agent");
        let warned: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("dropping request fields"))
            .collect();
        assert_eq!(warned.len(), 1, "{logs}");
        for part in [
            "\"max_tokens\"",
            "\"metadata\"",
            "\"context_management\"",
            "agent=\"-\"",
        ] {
            assert!(warned[0].contains(part), "{part}: {}", warned[0]);
        }
        assert!(!logs.contains("safeguards"), "{logs}");
    }

    /// codex backend が返した記述を、namespace が見せるモデルだけに絞って渡す。
    ///
    /// 記述を組み立てないので、gateway が持たない欄もそのまま届く。ここで
    /// `context_window` を見るのはその確認 — 欄を選んで写す実装だと落ちる。
    ///
    /// 絞り込みは `exclude` が担う (DR-0026)。catalog が取れた経路では
    /// catalog が勝つので、config の `models` は隠す手段にならない。
    #[tokio::test]
    async fn codex_models_carry_the_backend_description_for_visible_models() {
        // 本物と同じく、古い版を名乗る相手には何も見せない (実測 2026-09-07:
        // `client_version=0.43.0` で 0 件、`0.153.4` で 9 件)。新しい版の側は
        // 定数を参照する — リリースで版を上げただけでここが落ちないように。
        let backend = FakeUpstream::start(|_, req| {
            let current = format!("client_version={}", crate::discovery::CODEX_CLIENT_VERSION);
            let body = if req.contains(&current) {
                concat!(
                    r#"{"models":["#,
                    r#"{"slug":"m","display_name":"M","context_window":272000},"#,
                    r#"{"slug":"unlisted","display_name":"Unlisted"}"#,
                    r#"]}"#
                )
            } else {
                r#"{"models":[]}"#
            };
            (200, body.to_owned())
        })
        .await;

        let gw = gateway_with(
            &format!(
                r#"
[credentials.codex]
type = "codex_oauth"

[routes.codex]
provider = "openai"
credential = "codex"
url = "{}/backend-api/codex"
exclude = ["unlisted"]

[ns.default]
"#,
                backend.url
            ),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let listed = gw
            .codex_models(&ns(&gw), crate::discovery::CODEX_CLIENT_VERSION)
            .await
            .unwrap();
        assert_eq!(
            listed.len(),
            1,
            "only what this namespace shows reaches the client: {listed:?}"
        );
        assert_eq!(listed[0]["slug"], "m");
        assert_eq!(
            listed[0]["context_window"], 272_000,
            "fields the gateway does not model are carried, not rebuilt"
        );

        assert!(
            gw.codex_models(&ns(&gw), "0.43.0")
                .await
                .unwrap()
                .is_empty(),
            "the client's own version decides what the upstream shows"
        );
    }

    /// codex 経路を持たない namespace には見せるものが無い。
    ///
    /// Anthropic だけの経路から記述を作り出さない — 作れば必ず嘘になる。
    #[tokio::test]
    async fn a_namespace_without_a_codex_route_describes_nothing() {
        let spare = FakeUpstream::always(200).await;
        let gw = gateway(&format!(
            r#"
[routes.spare]
provider = "anthropic"
url = "{}"
models = ["m"]

[ns.default]
"#,
            spare.url
        ))
        .await;

        assert!(
            gw.codex_models(&ns(&gw), "0.153.4")
                .await
                .unwrap()
                .is_empty()
        );
    }

    // ---------------------------------------------------------------------
    // 本文の逐次 flush
    // ---------------------------------------------------------------------

    /// 1 つ届けるたびに、受け取ったと言われるまで次を送らない SSE upstream。
    ///
    /// gateway が本文を溜め込んでから流すと、最初の chunk がクライアントへ届かず
    /// 合図が来ないので、upstream は 2 つ目を送れないまま止まる。届いたかを時間の
    /// 広がりで測らないのは、負荷の高い機械で到着が詰まっても誤って落ちない
    /// ようにするため — 遅くなるだけで順序は崩れない。
    struct PacedUpstream {
        url: String,
        /// クライアントが受け取った chunk の数を upstream へ伝える合図。
        received: Arc<tokio::sync::Semaphore>,
    }

    impl PacedUpstream {
        async fn start(chunks: &'static [&'static str]) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let received = Arc::new(tokio::sync::Semaphore::new(0));
            let gate = Arc::clone(&received);
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return;
                    };
                    let gate = Arc::clone(&gate);
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                        let mut buf = vec![0u8; 65536];
                        let read = sock.read(&mut buf).await.unwrap_or(0);
                        if buf[..read].starts_with(b"GET ") {
                            let resp = format!(
                                "HTTP/1.1 200 X\r\ncontent-type: application/json\r\n\
content-length: {}\r\nconnection: close\r\n\r\n{MODELS}",
                                MODELS.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            return;
                        }
                        // 長さを名乗らず、閉じるまでを本文にする。
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\n\
connection: close\r\n\r\n",
                            )
                            .await;
                        for (i, chunk) in chunks.iter().enumerate() {
                            if i > 0 {
                                gate.acquire().await.expect("never closes").forget();
                            }
                            let _ = sock.write_all(chunk.as_bytes()).await;
                            let _ = sock.flush().await;
                        }
                    });
                }
            });
            Self {
                url: format!("http://{addr}"),
                received,
            }
        }
    }

    /// 本文を読みながら、chunk が 1 つ揃うたびに upstream へ次を許す。
    ///
    /// 読み出しはサーバが中継するときと同じく [`exchange::observe`] を通す
    /// (usage の読み取りも挟まった状態で測る)。返すのは読み切った本文。
    ///
    /// 待ちに上限を置くのは、溜め込みで詰まったときにテストを終わらせるため
    /// だけ。届く順序の判定には使っていない。
    async fn read_paced(
        gw: &Gateway<StaticStore>,
        forwarded: Forwarded,
        up: &PacedUpstream,
        markers: &[&str],
    ) -> String {
        let mut body = exchange::observe(
            forwarded.response.body,
            forwarded.usage,
            Arc::clone(gw.stats()),
            exchange::Attribution {
                at: now_unix(),
                credential: forwarded.credential.as_ref().map(CredentialId::as_str),
                model: &forwarded.model,
                origin: &forwarded.origin,
                pricing: forwarded.pricing.as_ref(),
            },
            tracing::Span::none(),
        )
        .with_completion(forwarded.completion);

        let mut seen = String::new();
        for (i, marker) in markers.iter().enumerate() {
            while !seen.contains(marker) {
                let next = tokio::time::timeout(std::time::Duration::from_secs(30), body.next())
                    .await
                    .unwrap_or_else(|_| {
                        panic!(
                            "chunk {i} ({marker}) did not reach the client while upstream \
                             held back the next one; the body is being buffered. got: {seen:?}"
                        )
                    });
                let bytes = next
                    .unwrap_or_else(|| panic!("the body ended before chunk {i}: {seen:?}"))
                    .expect("the body reads");
                seen.push_str(&String::from_utf8_lossy(&bytes));
            }
            up.received.add_permits(1);
        }
        while let Some(bytes) = body.next().await {
            seen.push_str(&String::from_utf8_lossy(&bytes.expect("the body reads")));
        }
        seen
    }

    const MESSAGES_CHUNKS: &[&str] = &[
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"one\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"two\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ];
    const MESSAGES_MARKERS: &[&str] = &[
        "message_start",
        "\"one\"",
        "\"two\"",
        "message_delta",
        "message_stop",
    ];

    /// Messages 形式の SSE は、upstream が送った分から順にクライアントへ届く。
    #[tokio::test]
    async fn a_messages_stream_is_flushed_chunk_by_chunk() {
        let up = PacedUpstream::start(MESSAGES_CHUNKS).await;
        let gw = gateway(&format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]
"#,
            up.url
        ))
        .await;

        let mut body = request();
        body["stream"] = json!(true);
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 200);

        let seen = read_paced(&gw, forwarded, &up, MESSAGES_MARKERS).await;
        assert_eq!(seen, MESSAGES_CHUNKS.concat(), "not a byte is changed");
    }

    /// keepalive で控える本流 (道具を持ち、系列を名乗る 1 本) も溜め込まない。
    ///
    /// 控えるための usage 読み取りと cache の判定は本文に挟まるので、そこで
    /// 待たされていないかを見る。
    #[tokio::test]
    async fn a_kept_main_stream_is_flushed_chunk_by_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let up = PacedUpstream::start(MESSAGES_CHUNKS).await;
        let gw = gateway(&format!(
            r#"
[stats]
dir = "{}"

[routes.a]
provider = "anthropic"
url = "{}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a"]

[[ns.default.cache]]
models = ["m"]
main = "keepalive"
"#,
            dir.path().display(),
            up.url
        ))
        .await;

        let mut body = request();
        body["stream"] = json!(true);
        body["tools"] = json!([{"name": "read"}]);
        body["system"] = json!([{"type": "text", "text": "you are here", "cache_control": {"type": "ephemeral"}}]);
        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                body,
                vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())],
            )
            .await
            .unwrap();
        assert_eq!(forwarded.response.status, 200);
        assert!(
            forwarded.cache_strategy.is_some(),
            "the keepalive rule applies to this call"
        );

        let seen = read_paced(&gw, forwarded, &up, MESSAGES_MARKERS).await;
        assert_eq!(seen, MESSAGES_CHUNKS.concat());
    }

    /// Responses 形式 (DR-0025) も、採用前判定 (DR-0014 §9) で最初の event を
    /// 読んだ後は溜め込まずに流す。
    #[tokio::test]
    async fn a_responses_stream_is_flushed_chunk_by_chunk() {
        const CHUNKS: &[&str] = &[
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"one\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"two\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"three\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":3}}}\n\n",
        ];
        let up = PacedUpstream::start(CHUNKS).await;
        let spare = FakeUpstream::always(200).await;
        let gw = gateway_with(
            &responses_config(&up.url, &spare.url),
            StaticStore::holding(valid_codex_credential()),
        )
        .await;

        let forwarded = gw
            .forward(
                &ns(&gw),
                NS,
                Ingress {
                    path: "/v1/responses",
                    query: None,
                    shape: RequestShape::Responses,
                },
                responses_request(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(forwarded.route, "codex");
        assert_eq!(forwarded.response.status, 200);

        let seen = read_paced(
            &gw,
            forwarded,
            &up,
            &[
                "response.created",
                "\"one\"",
                "\"two\"",
                "\"three\"",
                "response.completed",
            ],
        )
        .await;
        assert_eq!(seen, CHUNKS.concat(), "not a byte is changed");
    }

    /// 読み直しの試験で使う設定。`m` を `to` の経路へ送る。経路 `a` / `b` は
    /// どちらも書いておき、振り分けだけを変えられるようにする。
    fn two_routes(a: &str, b: &str, to: &str) -> String {
        format!(
            r#"
[routes.a]
provider = "anthropic"
url = "{a}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "{b}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["{to}"]
"#
        )
    }

    fn loaded(config_toml: &str) -> Config {
        let config: Config = toml::from_str(config_toml).unwrap();
        config.validate().unwrap();
        config
    }

    async fn forward_on(gw: &Gateway<StaticStore>, view: &NamespaceView) -> u16 {
        let forwarded = gw
            .forward(
                view,
                NS,
                Ingress {
                    path: "/v1/messages",
                    query: None,
                    shape: RequestShape::Messages,
                },
                request(),
                vec![],
            )
            .await
            .unwrap();
        let status = forwarded.response.status;
        drain(gw, forwarded).await;
        status
    }

    /// 差し替え前に掴んだリクエストは旧設定で最後まで走り、差し替え後の
    /// リクエストは新しい設定を見る (DR-0032 決定 3)。
    #[tokio::test]
    async fn a_request_keeps_the_configuration_it_started_with() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_routes(&a.url, &b.url, "a")).await;

        let started = ns(&gw);
        gw.reload(loaded(&two_routes(&a.url, &b.url, "b")))
            .await
            .unwrap();

        assert_eq!(forward_on(&gw, &started).await, 200);
        assert_eq!(
            (a.hits(), b.hits()),
            (1, 0),
            "the old routing still applies"
        );

        assert_eq!(forward_on(&gw, &ns(&gw)).await, 200);
        assert_eq!(
            (a.hits(), b.hits()),
            (1, 1),
            "the next request sees the new routing"
        );
    }

    /// 起動時に掴む欄が変わっていれば、他の欄も含めて何も差し替えない
    /// (DR-0032 決定 4)。
    #[tokio::test]
    async fn a_changed_fixed_field_refuses_the_whole_reload() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_routes(&a.url, &b.url, "a")).await;

        let moved = format!(
            "[server]\nlisten = \"127.0.0.1:1\"\n\n[stats]\nuncached_keep = 1\n{}",
            two_routes(&a.url, &b.url, "b")
        );
        let err = gw.reload(loaded(&moved)).await.unwrap_err();
        assert_eq!(err.fields(), ["[server] listen", "[stats]"]);
        let said = err.to_string();
        assert!(
            said.contains("[server] listen changed (127.0.0.1:11300 -> 127.0.0.1:1)"),
            "{said}"
        );
        assert!(said.contains("restart the unit"), "{said}");

        assert_eq!(forward_on(&gw, &ns(&gw)).await, 200);
        assert_eq!(
            (a.hits(), b.hits()),
            (1, 0),
            "the routing written next to the refused field is not applied either"
        );
    }

    /// 読み直しで足した経路のモデルは、返った時点で一覧に載っている。
    #[tokio::test]
    async fn a_route_added_by_a_reload_is_listed_when_it_returns() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_routes(&a.url, &b.url, "a")).await;
        assert!(!gw.models(&ns(&gw)).await.contains(&"n".to_owned()));

        let added = format!(
            r#"{}
[routes.c]
provider = "anthropic"
url = "{}"
models = ["n"]
"#,
            two_routes(&a.url, &b.url, "a"),
            b.url
        );
        let outcome = gw.reload(loaded(&added)).await.unwrap();

        assert!(outcome.warnings.is_empty());
        assert!(gw.models(&ns(&gw)).await.contains(&"n".to_owned()));
    }

    /// 一覧を取り直せなくても差し替えは済んでいて、理由は warnings に添わる。
    #[tokio::test]
    async fn a_reload_succeeds_even_when_the_model_list_cannot_be_refreshed() {
        // 閉じた口。一覧を聞きに行くと接続を断られる。
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let gw = gateway(&oauth_config(&closed_url)).await;

        let with_other = format!(
            "{}\n[[ns.other.routing]]\nmodels = [\"m\"]\nroutes = [\"a\"]\n",
            oauth_config(&closed_url)
        );
        let outcome = gw.reload(loaded(&with_other)).await.unwrap();

        assert!(
            gw.namespace("other").is_some(),
            "the configuration is swapped"
        );
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("route `a`"));
    }

    /// 読み直しの前に始まった一覧の取り直しが後から終わっても、新しい経路表の
    /// 一覧を旧い経路表のもので上書きしない (DR-0032 決定 3)。
    #[tokio::test]
    async fn a_model_list_fetched_for_the_previous_configuration_is_dropped() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // 一覧の問い合わせを受けたら知らせ、放してもらうまで答えない相手。
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_url = format!("http://{}", gate.local_addr().unwrap());
        let asked = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        {
            let (asked, release) = (Arc::clone(&asked), Arc::clone(&release));
            tokio::spawn(async move {
                let (mut sock, _) = gate.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let _ = sock.read(&mut buf).await;
                asked.notify_one();
                release.notified().await;
                let resp = format!(
                    "HTTP/1.1 200 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{MODELS}",
                    MODELS.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
        let gw =
            Arc::new(Gateway::new(&loaded(&oauth_config(&gate_url)), StaticStore::new()).unwrap());
        let refreshing = {
            let gw = Arc::clone(&gw);
            tokio::spawn(async move { gw.refresh_models().await })
        };
        asked.notified().await;

        // 経路 a を捨て、経路 x だけにする。
        let x = FakeUpstream::always(200).await;
        let replaced = format!(
            "[routes.x]\nprovider = \"anthropic\"\nurl = \"{}\"\nmodels = [\"m\"]\n\n[[ns.default.routing]]\nmodels = [\"m\"]\nroutes = [\"x\"]\n",
            x.url
        );
        gw.reload(loaded(&replaced)).await.unwrap();
        assert_eq!(gw.route_names(&ns(&gw), "m").await, ["x"]);

        release.notify_one();
        refreshing.await.unwrap();

        assert_eq!(
            gw.route_names(&ns(&gw), "m").await,
            ["x"],
            "the list fetched for route `a` did not overwrite the new one"
        );
    }

    /// 応じない upstream を待ち続けず、上限で打ち切って返る。
    #[tokio::test]
    async fn a_reload_does_not_wait_for_a_silent_upstream() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_routes(&a.url, &b.url, "a")).await;
        // 受け付けるが何も返さない相手。
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            gw.reload_within(
                loaded(&oauth_config(&silent_url)),
                std::time::Duration::from_millis(200),
            ),
        )
        .await
        .expect("the refresh is cut off at its limit")
        .unwrap();

        assert!(outcome.warnings[0].contains("did not arrive in time"));
        assert!(gw.namespace(NS).unwrap().config().routes.contains_key("a"));
    }

    // ---------- thinking の跨ぎ (DR-0035) ----------

    /// 2 つの relay 経路 (= 別 account) と、束縛と跨ぎの設定 (方針は既定の namespace に書く)。
    fn bound_config(first: &str, second: &str, bound: &str, policy: &str) -> String {
        format!(
            "account_bound_thinking = {bound}\n\n[ns.default]\non_thinking_crossing = \"{policy}\"\n{}",
            two_credentials(first, second)
        )
    }

    /// [`bound_config`] の、両経路が `m` と `n` の 2 つのモデルを扱う形。
    fn two_models_config(first: &str, second: &str, bound: &str, policy: &str) -> String {
        bound_config(first, second, bound, policy)
            .replace("models = [\"m\"]", "models = [\"m\", \"n\"]")
    }

    /// 履歴に thinking を持つ会話の 1 本。
    fn thinking_request() -> Value {
        thinking_request_for("m")
    }

    /// [`thinking_request`] のモデル違い。
    fn thinking_request_for(model: &str) -> Value {
        json!({
            "model": model,
            "max_tokens": 8,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "step one\nstep two\n", "signature": "sig"},
                    {"type": "redacted_thinking", "data": "opaque"},
                    {"type": "text", "text": "done"},
                ]},
                {"role": "user", "content": "next"},
            ],
            "metadata": {"user_id": r#"{"session_id":"s1"}"#},
        })
    }

    /// 変換後に届くはずの履歴。
    fn thinking_as_text_messages() -> Value {
        json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "step one\nstep two"},
                {"type": "text", "text": "done"},
            ]},
            {"role": "user", "content": "next"},
        ])
    }

    /// 同じ session id で別のモデルを呼ぶ、thinking を運ばない脇の 1 本 (権限判定など)。
    fn side_request(model: &str) -> Value {
        json!({
            "model": model,
            "max_tokens": 8,
            "thinking": {"type": "disabled"},
            "messages": [{"role": "user", "content": "is this allowed?"}],
            "metadata": {"user_id": r#"{"session_id":"s1"}"#},
        })
    }

    async fn forward_thinking<P: CredentialPersistence>(gw: &Gateway<P>) -> Forwarded {
        forward_body(gw, thinking_request()).await
    }

    async fn forward_body<P: CredentialPersistence>(gw: &Gateway<P>, body: Value) -> Forwarded {
        forward_in(gw, NS, body).await
    }

    async fn forward_in<P: CredentialPersistence>(
        gw: &Gateway<P>,
        ns_name: &str,
        body: Value,
    ) -> Forwarded {
        forward_with(gw, ns_name, body, vec![]).await
    }

    async fn forward_with<P: CredentialPersistence>(
        gw: &Gateway<P>,
        ns_name: &str,
        body: Value,
        headers: Vec<(String, String)>,
    ) -> Forwarded {
        gw.forward(
            &gw.namespace(ns_name).unwrap(),
            ns_name,
            Ingress {
                path: "/v1/messages",
                query: None,
                shape: RequestShape::Messages,
            },
            body,
            headers,
        )
        .await
        .unwrap()
    }

    /// Claude Code の 1 本が名乗るヘッダ。subagent は session に agent の id を足す。
    fn claude_code_headers(agent: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![(crate::session::SESSION_HEADER.to_owned(), "s1".to_owned())];
        if let Some(agent) = agent {
            headers.push((crate::session::AGENT_HEADER.to_owned(), agent.to_owned()));
        }
        headers
    }

    /// 連なり (agent) を名乗って、履歴に thinking を持つ 1 本を送る。
    async fn forward_as_agent<P: CredentialPersistence>(
        gw: &Gateway<P>,
        agent: Option<&str>,
        model: &str,
    ) -> Forwarded {
        forward_with(
            gw,
            NS,
            thinking_request_for(model),
            claude_code_headers(agent),
        )
        .await
    }

    /// 今までに流れた転送の知らせ (経路名と 2 つの印)。
    fn crossing_marks(watching: &mut events::Watching) -> Vec<(String, bool, bool)> {
        let mut marks = Vec::new();
        while let Ok(notice) = watching.try_recv() {
            if let Some(event) = notice.request() {
                let json = serde_json::to_value(event).unwrap();
                // 立っていない印は欄ごと出ない。
                for field in ["thinking_as_text", "thinking_dropped_by_switch"] {
                    assert_ne!(json.get(field), Some(&json!(false)), "{json}");
                }
                marks.push((
                    event.credential.clone(),
                    event.thinking_as_text,
                    event.thinking_dropped_by_switch,
                ));
            }
        }
        marks
    }

    /// 1 本目は a、2 本目は a が 500 で b、3 本目は a が戻る。
    async fn a_fails_once() -> FakeUpstream {
        FakeUpstream::start(|n, _| {
            let status = if n == 2 { 500 } else { 200 };
            (status, body_for(status))
        })
        .await
    }

    #[tokio::test]
    async fn thinking_as_text_converts_every_request_after_the_crossing() {
        let a = a_fails_once().await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&bound_config(
            &a.url,
            &b.url,
            r#"["m"]"#,
            "thinking_as_text",
        ))
        .await;
        let mut watching = gw.events().subscribe();

        for _ in 0..3 {
            assert_eq!(forward_thinking(&gw).await.response.status, 200);
        }

        let a_sent = a.requests();
        assert_eq!(
            sent_body(&a_sent[0]),
            thinking_request(),
            "before the crossing the body goes as-is"
        );
        assert_eq!(
            sent_body(&a_sent[1]),
            thinking_request(),
            "the starting account is tried first, unconverted"
        );
        assert_eq!(
            sent_body(&b.requests()[0])["messages"],
            thinking_as_text_messages()
        );
        assert_eq!(
            sent_body(&a_sent[2])["messages"],
            thinking_as_text_messages(),
            "back on the starting account the session keeps converting"
        );
        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), false, false),
                ("b".to_owned(), true, false),
                ("a".to_owned(), true, false),
            ]
        );
    }

    #[tokio::test]
    async fn drop_thinking_switches_with_the_body_unchanged() {
        let a = a_fails_once().await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&bound_config(&a.url, &b.url, r#"["m"]"#, "drop_thinking")).await;
        let mut watching = gw.events().subscribe();

        for _ in 0..3 {
            assert_eq!(forward_thinking(&gw).await.response.status, 200);
        }

        let body = |raw: &str| raw.split_once("\r\n\r\n").unwrap().1.to_owned();
        let a_sent = a.requests();
        assert_eq!(body(&b.requests()[0]), body(&a_sent[0]), "byte for byte");
        assert_eq!(body(&a_sent[2]), body(&a_sent[0]));
        // 開始 account へ戻っても、b で生まれた thinking は a では読めない。
        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), false, false),
                ("b".to_owned(), false, true),
                ("a".to_owned(), false, true),
            ]
        );
    }

    /// 同じ account のまま model だけ変えても跨ぎ。どの policy でも判定し、
    /// `thinking_as_text` は元の model へ戻っても変換を続ける。
    #[tokio::test]
    async fn a_model_crossing_on_the_same_account_is_a_crossing_under_every_policy() {
        for (policy, as_text, dropped) in [
            ("stay", false, true),
            ("drop_thinking", false, true),
            ("thinking_as_text", true, false),
        ] {
            let a = FakeUpstream::always(200).await;
            let b = FakeUpstream::always(200).await;
            let gw = gateway(&two_models_config(&a.url, &b.url, "[]", policy)).await;
            let mut watching = gw.events().subscribe();

            for model in ["m", "n", "m"] {
                let sent = forward_body(&gw, thinking_request_for(model)).await;
                assert_eq!(sent.response.status, 200, "{policy}");
            }

            assert_eq!(b.hits(), 0, "{policy}: every request stays on account a");
            assert_eq!(
                crossing_marks(&mut watching),
                [
                    ("a".to_owned(), false, false),
                    ("a".to_owned(), as_text, dropped),
                    ("a".to_owned(), as_text, dropped),
                ],
                "{policy}"
            );
            let a_sent = a.requests();
            assert_eq!(sent_body(&a_sent[0]), thinking_request_for("m"), "{policy}");
            for later in &a_sent[1..] {
                let messages = &sent_body(later)["messages"];
                if as_text {
                    assert_eq!(messages, &thinking_as_text_messages(), "{policy}");
                } else {
                    assert_eq!(messages, &thinking_request()["messages"], "{policy}");
                }
            }
        }
    }

    /// 2 つの namespace が同じ session の出所を共有し、跨ぎはそれぞれの方針で
    /// 扱う。方針を書かない namespace は最上位 (ここでは未記入) から `drop_thinking`。
    #[tokio::test]
    async fn namespaces_share_the_sources_and_judge_by_their_own_policy() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let config = format!(
            "account_bound_thinking = []\n\n[ns.text]\non_thinking_crossing = \"thinking_as_text\"\n\n[[ns.text.routing]]\nmodels = [\"m\"]\nroutes = [\"a\", \"b\"]\n{}",
            two_credentials(&a.url, &b.url)
        )
        .replace("models = [\"m\"]", "models = [\"m\", \"n\"]");
        let gw = gateway(&config).await;
        let mut watching = gw.events().subscribe();

        for (ns_name, model) in [(NS, "m"), ("text", "n"), (NS, "n")] {
            let sent = forward_in(&gw, ns_name, thinking_request_for(model)).await;
            assert_eq!(sent.response.status, 200, "{ns_name} {model}");
        }

        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), true, false),
                ("a".to_owned(), false, true),
            ],
            "the default namespace sees the crossing recorded through `text`"
        );
        let a_sent = a.requests();
        assert_eq!(
            sent_body(&a_sent[1])["messages"],
            thinking_as_text_messages()
        );
        assert_eq!(
            sent_body(&a_sent[2]),
            thinking_request_for("n"),
            "drop_thinking keeps the body"
        );
    }

    /// thinking を運ばない脇の呼び出しは、別 model でも出所に入らない。本流は
    /// 跨いだ扱いにならず、本文もそのまま。
    #[tokio::test]
    async fn a_side_call_without_thinking_does_not_cross_the_main_flow() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_models_config(
            &a.url,
            &b.url,
            r#"["m", "n"]"#,
            "thinking_as_text",
        ))
        .await;
        let mut watching = gw.events().subscribe();

        assert_eq!(forward_thinking(&gw).await.response.status, 200);
        assert_eq!(
            forward_body(&gw, side_request("n")).await.response.status,
            200
        );
        assert_eq!(forward_thinking(&gw).await.response.status, 200);

        let a_sent = a.requests();
        assert_eq!(
            sent_body(&a_sent[1]),
            side_request("n"),
            "the side call goes as-is"
        );
        assert_eq!(
            sent_body(&a_sent[2]),
            thinking_request(),
            "the main flow has not crossed"
        );
        assert!(
            crossing_marks(&mut watching)
                .iter()
                .all(|(_, as_text, dropped)| !as_text && !dropped)
        );
        let session = crate::session::derive(&thinking_request(), &[]);
        assert_eq!(
            gw.router
                .thinking_session(&ns(&gw), &session, None, "n")
                .starting_account(),
            None,
            "nothing was remembered for the side call's model"
        );
    }

    /// 同じ session の subagent が別のモデルで走っても、main は (main 自身が
    /// 跨いでいなければ) 跨いだ扱いにならず、本文もそのまま。subagent も自分の
    /// 連なりの中で同じモデルを続ける限り跨がない。
    #[tokio::test]
    async fn a_subagent_on_another_model_does_not_cross_the_main_flow() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_models_config(
            &a.url,
            &b.url,
            r#"["m", "n"]"#,
            "thinking_as_text",
        ))
        .await;
        let mut watching = gw.events().subscribe();

        for (agent, model) in [(None, "m"), (Some("x"), "n"), (Some("x"), "n"), (None, "m")] {
            let sent = forward_as_agent(&gw, agent, model).await;
            assert_eq!(sent.response.status, 200, "{agent:?} {model}");
        }

        let a_sent = a.requests();
        assert_eq!(
            sent_body(&a_sent[3]),
            thinking_request_for("m"),
            "the main flow goes as-is after the subagent ran on n"
        );
        assert_eq!(sent_body(&a_sent[2]), thinking_request_for("n"));
        assert!(
            crossing_marks(&mut watching)
                .iter()
                .all(|(_, as_text, dropped)| !as_text && !dropped)
        );
        let session = crate::session::derive(&thinking_request(), &[]);
        let start = |agent, model| {
            gw.router
                .thinking_session(&ns(&gw), &session, agent, model)
                .starting_account()
                .map(str::to_owned)
        };
        assert_eq!(
            start(None, "n"),
            None,
            "nothing of the subagent's model was remembered for the main flow"
        );
        assert_eq!(start(Some("x"), "n").as_deref(), Some("a"));
        assert_eq!(start(None, "m").as_deref(), Some("a"));
    }

    /// subagent が自分の連なりの中でモデルを替えれば、その subagent は跨いで
    /// 変換される。main と、別の (ネストした) subagent は巻き込まれない。
    #[tokio::test]
    async fn a_subagent_that_crosses_itself_is_converted_alone() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_models_config(&a.url, &b.url, "[]", "thinking_as_text")).await;
        let mut watching = gw.events().subscribe();

        let nested = {
            let mut headers = claude_code_headers(Some("y"));
            headers.push(("x-claude-code-parent-agent-id".to_owned(), "x".to_owned()));
            headers
        };
        assert_eq!(forward_as_agent(&gw, None, "m").await.response.status, 200);
        assert_eq!(
            forward_as_agent(&gw, Some("x"), "n").await.response.status,
            200
        );
        assert_eq!(
            forward_as_agent(&gw, Some("x"), "m").await.response.status,
            200
        );
        let sent = forward_with(&gw, NS, thinking_request_for("n"), nested).await;
        assert_eq!(sent.response.status, 200);
        assert_eq!(forward_as_agent(&gw, None, "m").await.response.status, 200);

        let a_sent = a.requests();
        assert_eq!(
            sent_body(&a_sent[2])["messages"],
            thinking_as_text_messages(),
            "the subagent crossed from n to m"
        );
        assert_eq!(
            sent_body(&a_sent[3]),
            thinking_request_for("n"),
            "the nested subagent has its own lineage"
        );
        assert_eq!(sent_body(&a_sent[4]), thinking_request_for("m"));
        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), false, false),
                ("a".to_owned(), true, false),
                ("a".to_owned(), false, false),
                ("a".to_owned(), false, false),
            ]
        );
    }

    /// agent を名乗らない 1 本 (main 直下の補助の呼び出し等) は main の連なりに
    /// 入る。履歴に thinking を持って別のモデルへ送れば、main と一緒に跨ぐ。
    #[tokio::test]
    async fn a_request_without_an_agent_id_joins_the_main_lineage() {
        let a = FakeUpstream::always(200).await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_models_config(&a.url, &b.url, "[]", "thinking_as_text")).await;
        let mut watching = gw.events().subscribe();

        assert_eq!(forward_as_agent(&gw, None, "m").await.response.status, 200);
        // ヘッダを何も持たない 1 本も、本文の session が同じなら main と同じ連なり。
        assert_eq!(
            forward_body(&gw, thinking_request_for("n"))
                .await
                .response
                .status,
            200
        );
        assert_eq!(forward_as_agent(&gw, None, "m").await.response.status, 200);

        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), true, false),
                ("a".to_owned(), true, false),
            ]
        );
    }

    /// `stay` は model の跨ぎでは候補を絞らない (それは client が選ぶ)。
    /// 開始 account に留めるのは、同じ model の出所がある時だけ。
    #[tokio::test]
    async fn stay_does_not_narrow_on_a_model_crossing() {
        let a = FakeUpstream::start_with_headers(&[("retry-after", "30")], |n, _| {
            let status = if n == 1 { 200 } else { 429 };
            (status, body_for(status))
        })
        .await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&two_models_config(&a.url, &b.url, r#"["m", "n"]"#, "stay")).await;
        let mut watching = gw.events().subscribe();

        assert_eq!(forward_thinking(&gw).await.response.status, 200);
        let crossed = forward_body(&gw, thinking_request_for("n")).await;

        assert_eq!(crossed.response.status, 200);
        assert_eq!(
            (a.hits(), b.hits()),
            (2, 1),
            "n has no starting account yet"
        );
        assert_eq!(
            crossing_marks(&mut watching),
            [
                ("a".to_owned(), false, false),
                ("a".to_owned(), false, true),
                ("b".to_owned(), false, true),
            ]
        );
    }

    #[tokio::test]
    async fn stay_answers_the_denial_of_the_starting_account_without_switching() {
        let a = FakeUpstream::start_with_headers(&[("retry-after", "30")], |n, _| {
            let status = if n == 1 { 200 } else { 429 };
            (status, body_for(status))
        })
        .await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&bound_config(&a.url, &b.url, r#"["m"]"#, "stay")).await;

        assert_eq!(forward_thinking(&gw).await.response.status, 200);
        let refused = forward_thinking(&gw).await;
        assert_eq!(refused.response.status, 429);
        assert_eq!(refused.response.headers.get("retry-after"), Some("30"));

        // 締め出された後は a にも当てず、全経路が締め出された時と同じ 429 を組む。
        let held = forward_thinking(&gw).await;
        assert_eq!(held.response.status, 429);
        assert!(held.response.headers.get("retry-after").is_some());
        assert_eq!(held.route, "router");
        assert_eq!((a.hits(), b.hits()), (2, 0), "never switched to b");
    }

    #[tokio::test]
    async fn a_model_without_the_binding_keeps_its_body_and_switches_freely() {
        let a = a_fails_once().await;
        let b = FakeUpstream::always(200).await;
        let gw = gateway(&bound_config(&a.url, &b.url, "[]", "thinking_as_text")).await;
        let mut watching = gw.events().subscribe();

        for _ in 0..3 {
            assert_eq!(forward_thinking(&gw).await.response.status, 200);
        }

        let body = |raw: &str| raw.split_once("\r\n\r\n").unwrap().1.to_owned();
        let a_sent = a.requests();
        let b_sent = b.requests();
        assert_eq!(body(&b_sent[0]), body(&a_sent[0]), "byte for byte");
        assert_eq!(
            (a.hits(), b.hits()),
            (2, 2),
            "unlocked, the session stays where it last passed"
        );
        assert_eq!(body(&b_sent[1]), body(&a_sent[0]));
        assert!(
            crossing_marks(&mut watching)
                .iter()
                .all(|(_, as_text, dropped)| !as_text && !dropped)
        );
    }

    /// 会話の状態を問う試験 (DR-0042) の設定。
    ///
    /// `a` は認証情報を持つ経路、`b` は持たない経路 (relay)。面は `default` と
    /// `other` の 2 つで、どちらも `m` を `a` → `b` の順に試す。
    fn sessions_config(dir: &std::path::Path, url: &str) -> String {
        format!(
            r#"
[stats]
dir = "{dir}"

[credentials.main]
type = "claude_oauth"

[routes.a]
provider = "anthropic"
credential = "main"
url = "{url}"
models = ["m"]

[routes.b]
provider = "anthropic"
url = "{url}"
models = ["m"]

[[ns.default.routing]]
models = ["m"]
routes = ["a", "b"]

[[ns.other.routing]]
models = ["m"]
routes = ["a", "b"]
"#,
            dir = dir.display(),
        )
    }

    /// 答えに出てはならない本文の目印。
    const KEPT_BODY_TEXT: &str = "the conversation itself must not leak";

    /// 会話 `session` の系列 `prefix` の控え。起点 `since_ms` に実リクエストが
    /// 来た直後の形 (送り直しは 0 本、期間は 8 時間)。
    fn kept_at(session: &str, prefix: &str, ns: &str, since_ms: i64) -> keepalive::Kept {
        keepalive::Kept {
            session_id: session.to_owned(),
            prefix: prefix.to_owned(),
            ns: ns.to_owned(),
            model: MODEL.to_owned(),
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

    /// 控えを置いた gateway (DR-0042 の試験用)。
    async fn sessions_gateway(dir: &std::path::Path, kept: &[keepalive::Kept]) -> Rig {
        let store = keepalive::store::Store::new(dir);
        for kept in kept {
            assert!(store.save(kept), "the fixture is kept");
        }
        let up = FakeUpstream::always(200).await;
        gateway(&sessions_config(dir, &up.url)).await
    }

    /// 1 つの会話の答えは、控えの欄と、控えから組んだ連鎖の見立てと、その系列が
    /// 試す経路をそのまま写す。本文は載らない。
    #[tokio::test]
    async fn a_session_answer_copies_what_was_kept() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let mut kept = kept_at("s-1", "2cf24dba", NS, since);
        kept.count = 2;
        kept.fires_at_ms = since + 3 * 55 * 60 * 1000 + 7_000;
        let gw = sessions_gateway(dir.path(), &[kept]).await;

        let answer = gw.session("s-1").await;
        let json = serde_json::to_value(&answer).unwrap();

        // 3 本目の予定から 8 時間の終わりまで、格子 (起点 + 55 分刻み) で
        // あと 6 本 (終わりを跨ぐ 1 本まで)。連鎖は 2 + 1 + 6 = 9 本で、
        // 9 本目が置く cache の終わりが `cache_until`。
        let refresh = 55 * 60 * 1000;
        assert_eq!(
            json,
            json!({
                "session_id": "s-1",
                "series": [{
                    "prefix": "2cf24dba",
                    "ns": NS,
                    "model": MODEL,
                    "route": "a",
                    "cache_notice": "notice-2cf24dba",
                    "cache_expires_at": since + (60 * 60 - 30) * 1000,
                    "cache_since": since,
                    "cache_count": 2,
                    "next_keepalive_at": since + 3 * refresh + 7_000,
                    "cache_until": since + 9 * refresh + 60 * 60 * 1000,
                    "cache_until_count": 9,
                    "routes": [
                        {"route": "a", "credential": "main"},
                        {"route": "b"},
                    ],
                }],
            }),
            "next_keepalive_at は格子でなく控えの予定、credential の無い経路は欄ごと出ない"
        );
        let text = json.to_string();
        assert!(
            !text.contains(KEPT_BODY_TEXT)
                && !text.contains("\"body\"")
                && !text.contains("\"headers\""),
            "the kept body and headers never appear in the answer: {text}"
        );
    }

    /// 控えの無い会話は、エラーではなく空の系列で答える。
    #[tokio::test]
    async fn a_session_without_kept_series_answers_empty() {
        let dir = tempfile::tempdir().unwrap();
        let gw = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", NS, 1_785_600_000_000)],
        )
        .await;

        assert_eq!(
            serde_json::to_value(gw.session("s-2").await).unwrap(),
            json!({"session_id": "s-2", "series": []})
        );
    }

    /// 1 つの会話が持つ系列は全部並び、`cache_since` の新しい順。
    ///
    /// `cache_notice` を持たない古い控えでも、欄は `null` で出る。
    #[tokio::test]
    async fn every_series_of_a_session_is_listed_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let mut old = kept_at("s-1", "0000000a", NS, since);
        old.cache_notice = None;
        let gw = sessions_gateway(
            dir.path(),
            &[
                old,
                kept_at("s-1", "0000000c", NS, since + 2_000),
                kept_at("s-1", "0000000b", NS, since + 1_000),
                kept_at("s-2", "0000000d", NS, since + 3_000),
            ],
        )
        .await;

        let answer = gw.session("s-1").await;
        let prefixes: Vec<&str> = answer.series.iter().map(|s| s.prefix.as_str()).collect();
        assert_eq!(prefixes, ["0000000c", "0000000b", "0000000a"]);

        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(
            json["series"][2].get("cache_notice"),
            Some(&Value::Null),
            "the field is always there, null when the kept series predates it"
        );
    }

    /// `routes` に載る印は上限 (`limited`) だけ。混雑 (`busy`) は印が付いて
    /// いても載らない。上限が複数効いていれば遅く開く方。
    #[tokio::test]
    async fn only_a_limit_shows_on_the_routes_of_a_series() {
        let dir = tempfile::tempdir().unwrap();
        let gw = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", NS, 1_785_600_000_000)],
        )
        .await;
        let now = now_unix();
        let a = preset_of(&gw, "a");
        a.deny(window_closed(now + 300), now);
        a.deny(
            Denial {
                until: now + 600,
                reason: Reason::Limited,
                scope: Scope::Model(MODEL.to_owned()),
            },
            now,
        );
        preset_of(&gw, "b").deny(
            Denial {
                until: now + 60,
                reason: Reason::Busy,
                scope: Scope::Model(MODEL.to_owned()),
            },
            now,
        );

        let json = serde_json::to_value(gw.session("s-1").await).unwrap();
        assert_eq!(
            json["series"][0]["routes"],
            json!([
                {"route": "a", "credential": "main", "limited": {"until": (now + 600) * 1000}},
                {"route": "b"},
            ]),
            "the later of the two limits, in Unix milliseconds; busy is not a limit"
        );
    }

    /// 他のモデルにしか効かない上限の印は、この系列の経路には載らない。
    #[tokio::test]
    async fn a_limit_on_another_model_does_not_show() {
        let dir = tempfile::tempdir().unwrap();
        let gw = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", NS, 1_785_600_000_000)],
        )
        .await;
        let now = now_unix();
        preset_of(&gw, "a").deny(
            Denial {
                until: now + 600,
                reason: Reason::Limited,
                scope: Scope::Model("m-other".to_owned()),
            },
            now,
        );
        preset_of(&gw, "b").deny(
            Denial {
                until: now + 600,
                reason: Reason::Limited,
                scope: Scope::Models("m-*".to_owned()),
            },
            now,
        );

        let json = serde_json::to_value(gw.session("s-1").await).unwrap();
        assert_eq!(
            json["series"][0]["routes"],
            json!([{"route": "a", "credential": "main"}, {"route": "b"}]),
        );
    }

    /// 期限の過ぎた上限の印も、残っている限りそのまま写す。
    ///
    /// 答えは印の写しで、問われた時点での判定はしない (DR-0042 決定 1)。過ぎて
    /// いるかは読む側が `limited.until` を壁時計と比べて決める。
    #[tokio::test]
    async fn a_limit_past_its_time_is_still_copied() {
        let dir = tempfile::tempdir().unwrap();
        let gw = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", NS, 1_785_600_000_000)],
        )
        .await;
        let now = now_unix();
        // 100 秒前に付き、10 秒前に期限が過ぎた印。
        preset_of(&gw, "a").deny(window_closed(now - 10), now - 100);
        // 期限ちょうどの印も同じ。
        preset_of(&gw, "b").deny(window_closed(now), now - 100);

        let json = serde_json::to_value(gw.session("s-1").await).unwrap();
        assert_eq!(
            json["series"][0]["routes"],
            json!([
                {"route": "a", "credential": "main", "limited": {"until": (now - 10) * 1000}},
                {"route": "b", "limited": {"until": now * 1000}},
            ]),
        );
    }

    /// 期限の過ぎた控えも、置き場に残っている限りそのまま写す。答えは控えを
    /// 消さない。
    ///
    /// 答えは控えの写しで、問われた時点での判定はしない (DR-0042 決定 1)。
    /// cache が切れたか・期間が終わったかは、読む側が `cache_expires_at` /
    /// `cache_until` を壁時計と比べて決める。控えを畳むのは送る直前の判断だけ。
    #[tokio::test]
    async fn a_kept_series_past_its_time_is_still_copied() {
        let dir = tempfile::tempdir().unwrap();
        let now_ms = now_unix_ms();
        // cache は 1 時間前に切れたが、期間 (8 時間) はまだ残っている控え。
        let expired = kept_at("s-1", "0000000a", NS, now_ms - 2 * 60 * 60 * 1000);
        // cache も期間も過ぎた控え。
        let finished = kept_at("s-1", "0000000b", NS, now_ms - 10 * 60 * 60 * 1000);
        assert!(expired.expires_at_ms < now_ms && expired.horizon_end_ms > now_ms);
        assert!(finished.expires_at_ms < now_ms && finished.horizon_end_ms < now_ms);
        let gw = sessions_gateway(dir.path(), &[expired.clone(), finished.clone()]).await;

        let answer = gw.session("s-1").await;
        let copied: Vec<(&str, i64, i64)> = answer
            .series
            .iter()
            .map(|s| (s.prefix.as_str(), s.cache_expires_at, s.cache_since))
            .collect();
        assert_eq!(
            copied,
            [
                ("0000000a", expired.expires_at_ms, expired.since_ms),
                ("0000000b", finished.expires_at_ms, finished.since_ms),
            ],
            "both are answered as kept, with the times that have already passed"
        );
        // 8 時間の期間の連鎖は 9 本で、9 本目が置く cache の終わり
        // (起点 + 9 × 55 分 + 1 時間) も 10 時間前の起点からはもう過ぎている。
        assert_eq!(
            answer.series[1].cache_until,
            finished.since_ms + 9 * 55 * 60 * 1000 + 60 * 60 * 1000,
            "cache_until is laid out from what was kept, even when it has passed"
        );
        assert!(answer.series[1].cache_until < now_ms);
        assert_eq!(
            gw.sessions(None).await.sessions.len(),
            1,
            "the list answers them too"
        );
        let store = keepalive::store::Store::new(dir.path());
        assert_eq!(
            store.load_meta_of("s-1").len(),
            2,
            "answering does not fold what was kept"
        );
    }

    /// 同じ `cache_since` の系列は `prefix` の昇順、先頭の系列の `cache_since` が
    /// 同じ会話は `session_id` の昇順。置き場を読む順に依らず、並びは毎回同じ。
    #[tokio::test]
    async fn ties_are_ordered_by_prefix_and_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let gw = sessions_gateway(
            dir.path(),
            &[
                kept_at("s-b", "0000000c", NS, since),
                kept_at("s-b", "0000000a", NS, since),
                kept_at("s-b", "0000000b", NS, since),
                kept_at("s-c", "0000000d", NS, since),
                kept_at("s-a", "0000000e", NS, since),
            ],
        )
        .await;

        let prefixes: Vec<String> = gw
            .session("s-b")
            .await
            .series
            .into_iter()
            .map(|s| s.prefix)
            .collect();
        assert_eq!(prefixes, ["0000000a", "0000000b", "0000000c"]);

        let sessions: Vec<String> = gw
            .sessions(None)
            .await
            .sessions
            .into_iter()
            .map(|session| session.session_id)
            .collect();
        assert_eq!(sessions, ["s-a", "s-b", "s-c"]);
    }

    /// 面が設定から消えた系列は、試す経路を持たない (`routes` は空)。
    #[tokio::test]
    async fn a_series_whose_namespace_is_gone_has_no_routes() {
        let dir = tempfile::tempdir().unwrap();
        let gw = sessions_gateway(
            dir.path(),
            &[kept_at("s-1", "2cf24dba", "gone", 1_785_600_000_000)],
        )
        .await;

        let answer = gw.session("s-1").await;
        assert_eq!(answer.series.len(), 1, "the kept series is still there");
        assert_eq!(answer.series[0].routes, []);
    }

    /// 一覧は会話ごとに系列を束ね、先頭の系列の `cache_since` の新しい順。
    /// `ns` で絞ると、その面の系列だけが残り、系列を持たなくなった会話は落ちる。
    #[tokio::test]
    async fn the_list_can_be_narrowed_to_a_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let gw = sessions_gateway(
            dir.path(),
            &[
                kept_at("s-1", "0000000a", NS, since),
                kept_at("s-1", "0000000b", "other", since + 4_000),
                kept_at("s-2", "0000000c", "other", since + 3_000),
                kept_at("s-3", "0000000d", NS, since + 2_000),
            ],
        )
        .await;

        let shape = |report: sessions::SessionsReport| -> Vec<(String, Vec<String>)> {
            report
                .sessions
                .into_iter()
                .map(|session| {
                    (
                        session.session_id,
                        session.series.into_iter().map(|s| s.prefix).collect(),
                    )
                })
                .collect()
        };
        let owned = |id: &str, prefixes: &[&str]| {
            (
                id.to_owned(),
                prefixes.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>(),
            )
        };

        assert_eq!(
            shape(gw.sessions(None).await),
            [
                owned("s-1", &["0000000b", "0000000a"]),
                owned("s-2", &["0000000c"]),
                owned("s-3", &["0000000d"]),
            ]
        );
        assert_eq!(
            shape(gw.sessions(Some(NS)).await),
            [owned("s-3", &["0000000d"]), owned("s-1", &["0000000a"])],
            "s-1 is ordered by what is left of it; s-2 has nothing left and is dropped"
        );
        let json = serde_json::to_value(gw.sessions(Some("nowhere")).await).unwrap();
        assert_eq!(json, json!({"sessions": []}));
    }

    /// 会話の id は英数字以外を潰して置き場の名前に使うので、`a b` と `a/b`
    /// は潰すと同じ形になる。同じ prefix で並べても、1 つの会話の答えには
    /// その id の控えだけが載り、どちらも欠けない。
    #[tokio::test]
    async fn a_session_id_folding_to_the_same_name_is_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let since = 1_785_600_000_000;
        let mut spaced = kept_at("a b", "0000000a", NS, since);
        spaced.cache_notice = Some("notice-spaced".to_owned());
        let mut slashed = kept_at("a/b", "0000000a", NS, since);
        slashed.cache_notice = Some("notice-slashed".to_owned());
        let gw = sessions_gateway(dir.path(), &[spaced, slashed]).await;

        let notices = |answer: sessions::SessionReport| -> Vec<Option<String>> {
            answer.series.into_iter().map(|s| s.cache_notice).collect()
        };
        assert_eq!(
            notices(gw.session("a b").await),
            [Some("notice-spaced".to_owned())]
        );
        assert_eq!(
            notices(gw.session("a/b").await),
            [Some("notice-slashed".to_owned())]
        );
        assert_eq!(
            notices(gw.session("a-b").await),
            Vec::<Option<String>>::new()
        );
    }

    /// 運用系の口の呼び手の確かめ方と鍵の持ち方 (DR-0043 決定 4〜6)。
    mod callers {
        use super::*;
        use crate::caller_keys::tests::FakeJwks;
        use crate::caller_keys::{PERIOD_SECS, REFETCH_INTERVAL_SECS, STALE_AFTER_SECS};
        use gateway_core::caller::{Reason, Status, Verified};

        const PATH: &str = "/llm-gateway/sessions";

        fn jwks_url(name: &str) -> url::Url {
            url::Url::parse(&format!("https://{name}.example/jwks.json")).unwrap()
        }

        /// `[callers.<name>]` を `(名前, jwks_url の名前)` で並べた設定。
        fn callers_config(callers: &[(&str, &str)]) -> Config {
            let text: String = callers
                .iter()
                .map(|(name, at)| format!("[callers.{name}]\njwks_url = \"{}\"\n", jwks_url(at)))
                .collect();
            loaded(&text)
        }

        fn callers_gateway(callers: &[(&str, &str)]) -> (Gateway<StaticStore>, Arc<FakeJwks>) {
            let mut gw = Gateway::new(&callers_config(callers), StaticStore::new()).unwrap();
            let fake = Arc::new(FakeJwks::default());
            gw.set_jwks_fetcher(Arc::clone(&fake) as Arc<dyn crate::caller_keys::FetchJwks>);
            (gw, fake)
        }

        /// 鍵 `signing_key(&[seed; 32])` で署名した `GET` の [`PATH`] 宛ての `Authorization` の値。
        fn bearer(seed: u8, kid: &str, iss: &str, iat: i64) -> Vec<u8> {
            use base64::Engine as _;
            use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
            use ed25519_dalek::Signer as _;
            let key = gateway_core::ns::jwt::signing_key(&[seed; 32]);
            let header = json!({"alg": "EdDSA", "typ": "request+jwt", "kid": kid});
            let claims = json!({
                "iss": iss,
                "aud": format!("GET {PATH}"),
                "iat": iat,
                "exp": iat + 10,
            });
            let input = format!(
                "{}.{}",
                B64.encode(serde_json::to_vec(&header).unwrap()),
                B64.encode(serde_json::to_vec(&claims).unwrap())
            );
            let signature = key.sign(input.as_bytes());
            format!("Bearer {input}.{}", B64.encode(signature.to_bytes())).into_bytes()
        }

        async fn verify(
            gw: &Gateway<StaticStore>,
            authorization: &[u8],
            now: i64,
        ) -> std::result::Result<Option<Verified>, Reason> {
            gw.verify_caller(Some(authorization), "GET", PATH, move || now)
                .await
        }

        /// `now` の `phase` 後から始まり、tokio の時計 (試験では止めて進める) と一緒に進む
        /// unix 秒の時計。秒は切り捨てる ([`now_unix`] と同じ)。
        fn ticking(now: i64, phase: std::time::Duration) -> impl Fn() -> i64 {
            let started = tokio::time::Instant::now();
            move || now + i64::try_from((phase + started.elapsed()).as_secs()).unwrap()
        }

        fn passed(caller: &str, kid: &str) -> std::result::Result<Option<Verified>, Reason> {
            Ok(Some(Verified {
                caller: caller.to_owned(),
                kid: kid.to_owned(),
            }))
        }

        /// 確かめる処理は HTTP の handler (複数スレッドの runtime) から呼べる。
        #[test]
        fn verifying_a_caller_is_send() {
            fn send<T: Send>(_: T) {}
            let (gw, _) = callers_gateway(&[]);
            send(gw.verify_caller(None, "GET", PATH, now_unix));
        }

        /// `[callers]` が無い unit は確かめない (`Authorization` があっても見ない)。
        #[tokio::test]
        async fn a_unit_without_callers_does_not_verify() {
            let (gw, fake) = callers_gateway(&[]);
            gw.fetch_caller_keys().await;
            assert_eq!(verify(&gw, b"Bearer junk", now_unix()).await, Ok(None));
            assert_eq!(
                gw.verify_caller(None, "GET", PATH, now_unix).await,
                Ok(None)
            );
            assert_eq!(fake.total_calls(), 0);
        }

        /// 起動時に全呼び手分を取り、取れた鍵で通す (取り直さない)。
        #[tokio::test]
        async fn the_start_fetches_every_caller() {
            let (gw, fake) = callers_gateway(&[("notifier", "n"), ("ops", "o")]);
            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            fake.serve(&jwks_url("o"), &[("o1", 2)]);
            gw.fetch_caller_keys().await;
            assert_eq!(fake.calls(&jwks_url("n")), 1);
            assert_eq!(fake.calls(&jwks_url("o")), 1);

            let now = now_unix();
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", now), now).await,
                passed("notifier", "n1")
            );
            assert_eq!(
                verify(&gw, &bearer(2, "o1", "ops", now), now).await,
                passed("ops", "o1")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 1);
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "ops", now), now).await,
                Err(Reason::UnknownKid),
                "another caller's iss is looked up in that caller's keys only"
            );
        }

        /// 起動時に取れなくても起動し、最初の request で取り直して通す。
        #[tokio::test]
        async fn a_failed_start_fetch_is_retried_by_the_first_request() {
            let (gw, fake) = callers_gateway(&[("notifier", "n")]);
            gw.fetch_caller_keys().await;
            assert_eq!(fake.calls(&jwks_url("n")), 1);

            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            let now = now_unix();
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", now), now).await,
                passed("notifier", "n1")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 2);
        }

        /// 未知の `kid` は取り直して通す。最小 interval の内の未知の `kid` は取り直さず 401。
        #[tokio::test]
        async fn an_unknown_kid_refetches_once_per_interval() {
            let (gw, fake) = callers_gateway(&[("notifier", "n")]);
            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            gw.fetch_caller_keys().await;

            fake.serve(&jwks_url("n"), &[("n1", 1), ("n2", 2)]);
            let now = now_unix();
            assert_eq!(
                verify(&gw, &bearer(2, "n2", "notifier", now), now).await,
                passed("notifier", "n2")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 2);

            fake.serve(&jwks_url("n"), &[("n1", 1), ("n2", 2), ("n3", 3)]);
            let soon = now + REFETCH_INTERVAL_SECS - 1;
            let refused = verify(&gw, &bearer(3, "n3", "notifier", soon), soon).await;
            assert_eq!(refused, Err(Reason::UnknownKid));
            assert_eq!(Reason::UnknownKid.status(), Status::Unauthorized);
            assert_eq!(
                fake.calls(&jwks_url("n")),
                2,
                "not fetched inside the interval"
            );

            let later = now + REFETCH_INTERVAL_SECS;
            assert_eq!(
                verify(&gw, &bearer(3, "n3", "notifier", later), later).await,
                passed("notifier", "n3")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 3);
        }

        /// 最後の成功から 66 分を過ぎた束では通さず (401)、request は取り直しの引き金になる
        /// (最小 interval は未知の `kid` と共通)。取り直せたら通る。
        #[tokio::test]
        async fn stale_keys_are_refused_and_refetched() {
            let (gw, fake) = callers_gateway(&[("notifier", "n")]);
            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            gw.fetch_caller_keys().await;
            let fetched = now_unix();

            let edge = fetched + STALE_AFTER_SECS - 1;
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", edge), edge).await,
                passed("notifier", "n1")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 1);

            fake.answer(&jwks_url("n"), Err("down".to_owned()));
            let late = fetched + STALE_AFTER_SECS + 1;
            let refused = verify(&gw, &bearer(1, "n1", "notifier", late), late).await;
            assert_eq!(refused, Err(Reason::KeysStale));
            assert_eq!(Reason::KeysStale.status(), Status::Unauthorized);
            assert_eq!(fake.calls(&jwks_url("n")), 2, "a stale request refetches");

            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            let soon = late + REFETCH_INTERVAL_SECS - 1;
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", soon), soon).await,
                Err(Reason::KeysStale)
            );
            assert_eq!(fake.calls(&jwks_url("n")), 2, "not inside the interval");

            let back = late + REFETCH_INTERVAL_SECS;
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", back), back).await,
                passed("notifier", "n1")
            );
            assert_eq!(fake.calls(&jwks_url("n")), 3);
        }

        /// 取り直しの後は、時計をその時点で読み直して確かめる。`exp` 直前の token が取得の
        /// 待ちの分だけ長く通らず、待ちで秒が変わらなければ早く断られもしない。
        #[tokio::test(start_paused = true)]
        async fn the_recheck_after_a_refetch_reads_the_clock_again() {
            use std::time::Duration;
            let now = now_unix();
            let late_in_the_second = Duration::from_millis(900);
            for (delay, phase, exp_after, expected) in [
                (
                    Duration::from_secs(6),
                    Duration::ZERO,
                    5,
                    Err(Reason::Expired),
                ),
                (
                    Duration::from_secs(4),
                    Duration::ZERO,
                    5,
                    passed("notifier", "n2"),
                ),
                // 0.2 秒の待ちで時計の秒が 1 つ進めば exp に届く。
                (
                    Duration::from_millis(200),
                    late_in_the_second,
                    1,
                    Err(Reason::Expired),
                ),
                // 進まなければ、待ったことを理由に早く断らない。
                (
                    Duration::from_millis(200),
                    Duration::ZERO,
                    1,
                    passed("notifier", "n2"),
                ),
                (
                    Duration::ZERO,
                    late_in_the_second,
                    1,
                    passed("notifier", "n2"),
                ),
            ] {
                let (gw, fake) = callers_gateway(&[("notifier", "n")]);
                fake.serve(&jwks_url("n"), &[("n1", 1)]);
                gw.fetch_caller_keys().await;
                fake.serve_once_after(&jwks_url("n"), &[("n1", 1), ("n2", 2)], delay);
                // exp = now + exp_after。
                let token = bearer(2, "n2", "notifier", now + exp_after - 10);
                let verified = gw
                    .verify_caller(Some(&token), "GET", PATH, ticking(now, phase))
                    .await;
                assert_eq!(
                    verified, expected,
                    "waited {delay:?} from {phase:?} into the second, exp in {exp_after}s"
                );
                assert_eq!(fake.calls(&jwks_url("n")), 2);
            }
            assert_eq!(Reason::Expired.status(), Status::Unauthorized);
        }

        /// 取り直しに成功したら丸ごと置き換わり、消えた `kid` は通らない。
        #[tokio::test]
        async fn a_refetch_replaces_the_keys() {
            let (gw, fake) = callers_gateway(&[("notifier", "n")]);
            fake.serve(&jwks_url("n"), &[("n1", 1)]);
            gw.fetch_caller_keys().await;

            fake.serve(&jwks_url("n"), &[("n2", 2)]);
            let now = now_unix();
            assert_eq!(
                verify(&gw, &bearer(2, "n2", "notifier", now), now).await,
                passed("notifier", "n2")
            );
            let later = now + PERIOD_SECS;
            assert_eq!(
                verify(&gw, &bearer(1, "n1", "notifier", later), later).await,
                Err(Reason::UnknownKid),
                "n1 is gone from the JWKS, so the refetch does not bring it back"
            );
        }

        /// 読み直しで消えた呼び手の鍵は捨て、増えた (`jwks_url` が変わった) 呼び手の鍵は
        /// 取る。変わらない呼び手は取り直さない。取れなかった呼び手は警告に出る。
        #[tokio::test]
        async fn a_reload_drops_gone_callers_and_fetches_new_ones() {
            let (gw, fake) = callers_gateway(&[("gone", "g"), ("kept", "k"), ("moved", "m")]);
            for (at, seed) in [("g", 1), ("k", 2), ("m", 3), ("m2", 4)] {
                fake.serve(&jwks_url(at), &[(&format!("{at}1"), seed)]);
            }
            gw.fetch_caller_keys().await;

            let outcome = gw
                .reload_within(
                    callers_config(&[("kept", "k"), ("moved", "m2"), ("new", "x")]),
                    std::time::Duration::from_secs(1),
                )
                .await
                .unwrap();
            assert_eq!(
                gw.caller_keys.urls(),
                [jwks_url("k"), jwks_url("m2"), jwks_url("x")].into(),
            );
            assert_eq!(
                fake.calls(&jwks_url("k")),
                1,
                "an unchanged caller is not refetched"
            );
            assert_eq!(fake.calls(&jwks_url("m2")), 1);
            assert_eq!(fake.calls(&jwks_url("x")), 1);
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|w| w.contains("[callers.new]") && !w.contains("x.example")),
                "{:?}",
                outcome.warnings
            );

            let now = now_unix();
            assert_eq!(
                verify(&gw, &bearer(1, "g1", "gone", now), now).await,
                Err(Reason::UnknownIss)
            );
            assert_eq!(
                verify(&gw, &bearer(4, "m21", "moved", now), now).await,
                passed("moved", "m21")
            );
            assert_eq!(
                verify(&gw, &bearer(3, "m1", "moved", now), now).await,
                Err(Reason::UnknownKid),
                "the old jwks_url's keys are not used"
            );

            gw.reload_within(callers_config(&[]), std::time::Duration::from_secs(1))
                .await
                .unwrap();
            assert!(gw.caller_keys.urls().is_empty());
            assert_eq!(verify(&gw, b"Bearer junk", now).await, Ok(None));
        }
    }
}
