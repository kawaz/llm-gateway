//! provider が抽出し、core が集計する metering の正規形。
//!
//! トークン区分は provider の追加で増えるため閉じた enum にしない。既知の区分は
//! constructor で綴りを揃え、未知の区分も同じ map に失わず保持する。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 拡張可能なトークン区分。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TokenKind(String);

impl TokenKind {
    pub const INPUT_NAME: &'static str = "input";
    pub const OUTPUT_NAME: &'static str = "output";
    pub const INPUT_CACHE_CREATION_NAME: &'static str = "input.cache_creation";
    /// キャッシュ書き込みのうち、寿命の長い方 (1 時間)。
    ///
    /// TTL 別の単価差を持つ upstream があるので、綴りを core で揃える。値は
    /// [`Self::INPUT_CACHE_CREATION_NAME`] の内数。
    pub const INPUT_CACHE_CREATION_1H_NAME: &'static str = "input.cache_creation.ephemeral_1h";
    /// キャッシュ書き込みのうち、寿命の短い方 (5 分)。同じく親の内数。
    pub const INPUT_CACHE_CREATION_5M_NAME: &'static str = "input.cache_creation.ephemeral_5m";
    pub const INPUT_CACHE_READ_NAME: &'static str = "input.cache_read";
    pub const OUTPUT_REASONING_NAME: &'static str = "output.reasoning";

    pub fn new(kind: impl Into<String>) -> Self {
        Self(kind.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn input() -> Self {
        Self::new(Self::INPUT_NAME)
    }

    pub fn output() -> Self {
        Self::new(Self::OUTPUT_NAME)
    }

    pub fn input_cache_creation() -> Self {
        Self::new(Self::INPUT_CACHE_CREATION_NAME)
    }

    pub fn input_cache_creation_1h() -> Self {
        Self::new(Self::INPUT_CACHE_CREATION_1H_NAME)
    }

    pub fn input_cache_creation_5m() -> Self {
        Self::new(Self::INPUT_CACHE_CREATION_5M_NAME)
    }

    pub fn input_cache_read() -> Self {
        Self::new(Self::INPUT_CACHE_READ_NAME)
    }

    pub fn output_reasoning() -> Self {
        Self::new(Self::OUTPUT_REASONING_NAME)
    }
}

impl From<&str> for TokenKind {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for TokenKind {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl std::fmt::Display for TokenKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 1 応答から抽出したトークン数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub tokens: BTreeMap<TokenKind, u64>,
}

impl TokenUsage {
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    pub fn get(&self, kind: &TokenKind) -> Option<u64> {
        self.tokens.get(kind).copied()
    }

    /// 累積値を取り込む。後から届いた観測が同じ区分を上書きする。
    pub fn set(&mut self, kind: impl Into<TokenKind>, count: u64) {
        self.tokens.insert(kind.into(), count);
    }

    /// 別の応答分を集計へ足す。
    pub fn add_assign(&mut self, other: &Self) {
        for (kind, count) in &other.tokens {
            *self.tokens.entry(kind.clone()).or_default() += count;
        }
    }

    /// 内数として分けた分 (`share`) を区分ごとに引いた残り。
    ///
    /// 0 まで減った区分は欄ごと落とす。`share` の方が多い区分も 0 で止める
    /// (観測値は upstream 任せで、負の数を作らない)。
    fn without(&self, share: &Self) -> Self {
        let tokens = self
            .tokens
            .iter()
            .filter_map(|(kind, count)| {
                let rest = count.saturating_sub(share.get(kind).unwrap_or(0));
                (rest > 0).then(|| (kind.clone(), rest))
            })
            .collect();
        Self { tokens }
    }
}

/// トークン区分ごとの USD / 100 万トークン。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub rates: BTreeMap<TokenKind, f64>,
    /// 内訳区分 → その値を含んでいる親区分。
    ///
    /// 単価の違う内訳を親と一緒に課金するための宣言。内訳が届く記録では
    /// 内訳がそれぞれの単価で、届かない記録では親が全量を負担する
    /// ([`Self::billable`])。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refines: BTreeMap<TokenKind, TokenKind>,
    /// prompt が長い 1 本に当てる単価。prompt の長さで単価を変えないモデルは `None`。
    ///
    /// 内訳の宣言 ([`Self::refines`]) は `rates` と共通で使う。課金の区分の
    /// 重なり方は upstream の数え方で決まり、単価の高低では変わらないため。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContext>,
}

/// prompt の長さで切り替わる単価 (upstream の料金表で「long context」と呼ばれる値付け)。
///
/// 判定は **1 本ごと**。prompt の長さは cache の読み書きを含む入力の全量
/// ([`Pricing::prompt_tokens`]) で、しきい値を超えた 1 本はその全区分
/// (cache 分と output も) にこちらの単価が当たる。前後の 1 本の単価には
/// 影響しない。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LongContext {
    /// この数を**超えた** prompt に当てる。ちょうどこの数の 1 本は `rates` の側。
    pub prompt_over: u64,
    /// 区分ごとの USD / 100 万トークン。
    pub rates: BTreeMap<TokenKind, f64>,
}

impl Pricing {
    /// 積んだ usage の額。
    ///
    /// `usage` は 1 本でも何本分の和でもよい。`long_context` はそのうち
    /// 長い prompt の単価に当たる 1 本の分 (内数) で、そこだけ
    /// [`LongContext::rates`] で、残りは [`Self::rates`] で課金する。1 本分の
    /// usage なら、[`Self::is_long_context`] が真のときに `usage` 自身を、偽なら
    /// 空を渡す。
    ///
    /// 分けた数を引数で受けるのは、何本分かを足した後の usage からは、どの
    /// 1 本がしきい値を超えていたかを取り戻せないため。和の prompt の長さで
    /// 判定すると、しきい値に遠く届かない 1 本の積み重ねが高い単価になる。
    ///
    /// 長い prompt の単価を持たない行では、`long_context` も `rates` で課金する
    /// (単価表から区分が消えたら、記録に分けてあった分も今の表どおりになる)。
    ///
    /// 単価を持つ区分だけを課金する。usage に provider 固有の内訳や親区分の
    /// subset が同居していても、単価表へ明示していない区分は合計へ入らない。
    /// 重複しない課金軸の選択は provider の Metering がこの map を組み立てる
    /// 時点で行う。
    pub fn cost(&self, usage: &TokenUsage, long_context: &TokenUsage) -> f64 {
        let usd = match &self.long_context {
            Some(tier) => {
                self.cost_at(&self.rates, &usage.without(long_context))
                    + self.cost_at(&tier.rates, long_context)
            }
            None => self.cost_at(&self.rates, usage),
        };
        round_usd(usd)
    }

    /// この 1 本が長い prompt の単価に当たるか。
    ///
    /// しきい値を超えたら真で、ちょうどしきい値の 1 本は偽 (「over 100,000
    /// tokens」)。prompt の長さで単価を変えないモデルでは常に偽。
    pub fn is_long_context(&self, usage: &TokenUsage) -> bool {
        self.long_context
            .as_ref()
            .is_some_and(|tier| self.prompt_tokens(usage) > tier.prompt_over)
    }

    /// 1 本の prompt の長さ。cache の読み出しと書き込みを含む入力の全量。
    ///
    /// `input` が cache 分を含むかどうかは upstream で違うので、内訳の宣言
    /// ([`Self::exclusive`]) で cache でない入力に揃えてから cache の読み書きを
    /// 足す。cache 込みの総数を返す upstream では総数そのものになり、含まない
    /// upstream では 3 つの和になる。cache write の TTL 別の内訳は
    /// `input.cache_creation` の内数なので足さない。
    pub fn prompt_tokens(&self, usage: &TokenUsage) -> u64 {
        let count = |kind: TokenKind| usage.get(&kind).unwrap_or(0);
        self.exclusive(usage, &TokenKind::input())
            + count(TokenKind::input_cache_read())
            + count(TokenKind::input_cache_creation())
    }

    /// `rates` に挙げた区分を足し合わせた額 (丸める前)。
    fn cost_at(&self, rates: &BTreeMap<TokenKind, f64>, usage: &TokenUsage) -> f64 {
        rates.iter().fold(0.0, |total, (kind, rate)| {
            total + self.billable(rates, usage, kind) as f64 * rate / 1_000_000.0
        })
    }

    /// この区分に何トークン課金するか。
    ///
    /// 親区分は、**単価を持つ内訳の分を引いた残り**だけを負担する。内訳の単価が
    /// 親と違う (キャッシュ書き込みの寿命別の値付け等) 場合に、内訳を別立てで
    /// 課金しても親と二重に数えないため。
    ///
    /// 内訳の届かない記録 — 内訳を返さない provider、内訳を持たない過去日
    /// (DR-0011: 記録はトークン数だけで、USD は閲覧のたびに換算する) — では
    /// 引く相手がいないので、親が全量を負担する = 従来どおりの計算になる。
    ///
    /// 単価を書いていない内訳は引かない。引いてしまうと、その分がどの区分でも
    /// 課金されずに消える。
    fn billable(
        &self,
        rates: &BTreeMap<TokenKind, f64>,
        usage: &TokenUsage,
        kind: &TokenKind,
    ) -> u64 {
        self.remainder(usage, kind, |child| rates.contains_key(child))
    }

    /// この区分のうち、宣言された内訳のどれにも入らない分。
    ///
    /// 閲覧に出す数を upstream の数え方に依らず揃えるための値 (DR-0029)。
    /// `input` を cache 込みの総数で返す upstream の数も、ここを通すと
    /// 「cache でない入力」になる。[`Self::billable`] と違って単価の有無を
    /// 問わず引く — 引いた分は内訳の欄に数として残るので、消えない。
    pub fn exclusive(&self, usage: &TokenUsage, kind: &TokenKind) -> u64 {
        self.remainder(usage, kind, |_| true)
    }

    /// 親区分から、`counts` が認めた内訳を引いた残り。
    fn remainder(
        &self,
        usage: &TokenUsage,
        kind: &TokenKind,
        counts: impl Fn(&TokenKind) -> bool,
    ) -> u64 {
        let detailed: u64 = self
            .refines
            .iter()
            .filter(|(child, parent)| *parent == kind && counts(child))
            .map(|(child, _)| usage.get(child).unwrap_or(0))
            .sum();
        // 内訳の合計が親を超えていても負にしない (観測値は upstream 任せ)。
        usage.get(kind).unwrap_or(0).saturating_sub(detailed)
    }
}

/// 応答本文を読み終えて分かったこと。
///
/// 消費したトークンと**どう終わったか**は、どちらも応答本文にしか載らない。
/// 読む役を 2 つ立てると同じバイト列を 2 度なぞることになるので、1 度の観測で
/// 両方を持ち帰る。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// 読めた usage。載っていなければ `None` (`count_tokens` のような、
    /// 消費を報告しない応答がこれ)。
    pub usage: Option<TokenUsage>,
    /// upstream が言った終わり方 (`end_turn` / `tool_use` / `max_tokens` …)。
    ///
    /// 値は**写すだけで解釈しない** — 語彙を持っているのは upstream で、
    /// こちらが知っている語の一覧を持つと、増えた語を落とす。載っていない
    /// 応答 (途中で切れた / この方言が報告しない) では `None`。
    pub stop_reason: Option<String>,
}

/// 応答本文を変更せず、通過した chunk から観測する。
pub trait UsageObserver: Send {
    fn observe(&mut self, chunk: &[u8]);
    fn finish(self: Box<Self>) -> Outcome;
}

/// 集計の 1 行 (credential × モデル) に当てる単価を答える役。
///
/// 記録に残るのはトークン数だけで、USD は**読み出しのたびに**換算する
/// (DR-0011)。その換算に要る単価を持っているのは、答えた経路の provider
/// (DR-0014 §4)。集計の器 ([`crate::stats::Stats`]) は単価表を持たず、
/// この役へ聞く。
///
/// 鍵に credential を含めるのは、同じモデル名でも経路によって値付けが違い
/// うるため。認証情報を持たない経路 ([`crate::stats::NO_CREDENTIAL`]) や
/// 設定から消えた名前も引かれるので、実装側は「この名前は知らない」を
/// `None` ではなくモデル名からの解決で埋めてよい。
pub trait PricingSource {
    fn pricing(&self, credential: &str, model: &str) -> Option<Pricing>;
}

/// 合計を足し込むときも同じ丸めを通す。
pub fn round_usd(usd: f64) -> f64 {
    (usd * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 標準区分の綴りを固定しつつ、provider 固有区分も同じ形で保持できる。
    #[test]
    fn token_kinds_are_open_ended() {
        let mut usage = TokenUsage::default();
        usage.set(TokenKind::input(), 10);
        usage.set(TokenKind::output_reasoning(), 4);
        usage.set("provider.batch_prediction", 3);

        assert_eq!(usage.get(&TokenKind::input()), Some(10));
        assert_eq!(usage.get(&TokenKind::output_reasoning()), Some(4));
        assert_eq!(
            usage.get(&TokenKind::new("provider.batch_prediction")),
            Some(3),
            "unknown categories are not collapsed into other"
        );
    }

    /// Pricing に無い detail は保存しても課金へ重ねない。
    #[test]
    fn unpriced_subset_details_are_not_double_charged() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([
                (TokenKind::input(), 1_000_000),
                (TokenKind::new("input.cached_detail"), 900_000),
            ]),
        };
        let pricing = Pricing {
            rates: BTreeMap::from([(TokenKind::input(), 5.0)]),
            ..Pricing::default()
        };

        assert_eq!(pricing.cost(&usage, &TokenUsage::default()), 5.0);
        assert_eq!(
            usage.get(&TokenKind::new("input.cached_detail")),
            Some(900_000),
            "non-billed breakdowns are still kept as observed values"
        );
    }

    /// 単価を定義した独立区分はそれぞれ合計へ入る。
    #[test]
    fn every_priced_kind_contributes() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([
                (TokenKind::input(), 1_000_000),
                (TokenKind::output(), 1_000_000),
                (TokenKind::input_cache_read(), 1_000_000),
            ]),
        };
        let pricing = Pricing {
            rates: BTreeMap::from([
                (TokenKind::input(), 5.0),
                (TokenKind::output(), 25.0),
                (TokenKind::input_cache_read(), 0.5),
            ]),
            ..Pricing::default()
        };

        assert_eq!(pricing.cost(&usage, &TokenUsage::default()), 30.5);
    }

    /// 内訳を別単価で課金する表。親は内訳の残りだけを負担する。
    fn split_cache_write() -> Pricing {
        Pricing {
            rates: BTreeMap::from([
                (TokenKind::input_cache_creation(), 1.25),
                (TokenKind::input_cache_creation_1h(), 2.0),
            ]),
            refines: BTreeMap::from([(
                TokenKind::input_cache_creation_1h(),
                TokenKind::input_cache_creation(),
            )]),
            long_context: None,
        }
    }

    /// 内訳が届いた分はその単価で、残りは親の単価で課金する。
    #[test]
    fn a_priced_breakdown_replaces_its_share_of_the_parent() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([
                (TokenKind::input_cache_creation(), 1_000_000),
                (TokenKind::input_cache_creation_1h(), 600_000),
                (TokenKind::input_cache_creation_5m(), 400_000),
            ]),
        };

        // 1h 60 万 x $2 + 残り 40 万 x $1.25 = $1.2 + $0.5。
        assert_eq!(
            split_cache_write().cost(&usage, &TokenUsage::default()),
            1.7
        );
    }

    /// 内訳の無い記録では、親が全量を負担する。
    ///
    /// 過去日や、内訳を返さない provider の記録が従来どおりに計算される。
    #[test]
    fn a_parent_without_a_breakdown_is_charged_in_full() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([(TokenKind::input_cache_creation(), 1_000_000)]),
        };

        assert_eq!(
            split_cache_write().cost(&usage, &TokenUsage::default()),
            1.25
        );
    }

    /// 内訳の合計が親を超えていても、負の課金にはしない。
    #[test]
    fn an_oversized_breakdown_does_not_go_negative() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([
                (TokenKind::input_cache_creation(), 100),
                (TokenKind::input_cache_creation_1h(), 1_000_000),
            ]),
        };

        // 親の取り分は 0 まで。1h の 100 万 x $2 だけが残る。
        assert_eq!(
            split_cache_write().cost(&usage, &TokenUsage::default()),
            2.0
        );
    }

    /// 単価を書いていない内訳は親から引かない。
    ///
    /// 引くと、その分がどの区分でも課金されずに消える。
    #[test]
    fn an_unpriced_breakdown_is_not_subtracted() {
        let usage = TokenUsage {
            tokens: BTreeMap::from([
                (TokenKind::input_cache_creation(), 1_000_000),
                (TokenKind::input_cache_creation_5m(), 1_000_000),
            ]),
        };
        // 5m は親と同じ単価なので単価表に持たない = 親が全量を負担する。
        assert_eq!(
            split_cache_write().cost(&usage, &TokenUsage::default()),
            1.25
        );
    }

    // ---------- prompt の長さで切り替わる単価 ----------
    //
    // 単価が「1 本の prompt がしきい値を超えたか」で変わるモデルがある
    // (Anthropic の Long context pricing)。ここで固定するのは仕組みの側:
    //
    // - prompt の長さ = cache でない入力 + cache read + cache write (1 本ごと)
    // - しきい値ちょうどは安い側、1 つでも超えたら高い側
    // - 高い側に当たった 1 本は、cache 分も output も全区分が高い単価
    // - 何本分かの和は、どの 1 本が超えていたかを別に受け取って分けて課金する
    //
    // 単価の実際の数字は単価表 (`preset::pricing`) の試験が持つ。

    /// 区分ごとの usage を組む。
    fn usage_of(counts: &[(TokenKind, u64)]) -> TokenUsage {
        TokenUsage {
            tokens: counts.iter().cloned().collect(),
        }
    }

    /// 1000 トークンを超えた 1 本は 10 倍の単価になる表。
    ///
    /// 数字は計算を追いやすくするためのもの。cache write の 1 時間の内訳が親と
    /// 違う単価を持つ (内訳の宣言が高い側でも効くことを見るため)。
    fn tiered() -> Pricing {
        Pricing {
            rates: BTreeMap::from([
                (TokenKind::input(), 1.0),
                (TokenKind::output(), 5.0),
                (TokenKind::input_cache_creation(), 1.25),
                (TokenKind::input_cache_creation_1h(), 2.0),
                (TokenKind::input_cache_read(), 0.1),
            ]),
            refines: BTreeMap::from([(
                TokenKind::input_cache_creation_1h(),
                TokenKind::input_cache_creation(),
            )]),
            long_context: Some(LongContext {
                prompt_over: 1000,
                rates: BTreeMap::from([
                    (TokenKind::input(), 10.0),
                    (TokenKind::output(), 50.0),
                    (TokenKind::input_cache_creation(), 12.5),
                    (TokenKind::input_cache_creation_1h(), 20.0),
                    (TokenKind::input_cache_read(), 1.0),
                ]),
            }),
        }
    }

    /// prompt の長さは cache の読み書きを含む入力の全量。
    ///
    /// `input` が cache 分を含まない upstream (Anthropic) では 3 つの和。TTL 別の
    /// 内訳 (1h) は cache write の内数なので、足すと二重に数える。
    #[test]
    fn the_prompt_counts_the_cache_reads_and_writes_once() {
        let usage = usage_of(&[
            (TokenKind::input(), 10),
            (TokenKind::input_cache_read(), 700),
            (TokenKind::input_cache_creation(), 300),
            (TokenKind::input_cache_creation_1h(), 300),
            (TokenKind::output(), 9_999),
        ]);
        assert_eq!(
            tiered().prompt_tokens(&usage),
            1010,
            "output is not part of the prompt"
        );
    }

    /// `input` を cache 込みの総数で返す upstream (OpenAI) では、総数がそのまま
    /// prompt の長さ。
    ///
    /// 内訳の宣言 (cache read / cache write → input) で cache でない入力に揃えて
    /// から足すので、cache 分を 2 度数えない。
    #[test]
    fn a_total_input_is_not_counted_twice() {
        let openai = Pricing {
            refines: BTreeMap::from([
                (TokenKind::input_cache_read(), TokenKind::input()),
                (TokenKind::input_cache_creation(), TokenKind::input()),
            ]),
            ..tiered()
        };
        let usage = usage_of(&[
            (TokenKind::input(), 1000),
            (TokenKind::input_cache_read(), 600),
            (TokenKind::input_cache_creation(), 300),
        ]);
        assert_eq!(openai.prompt_tokens(&usage), 1000);
    }

    /// しきい値ちょうどの 1 本は安い側、1 つ超えたら高い側。
    ///
    /// 公式の文言が「over 100,000 tokens」なので、境界の値そのものは超えて
    /// いない。cache read だけで超える 1 本も高い側 (cache hit でも prompt の
    /// 長さには入る)。
    #[test]
    fn the_threshold_itself_is_not_over_it() {
        let p = tiered();
        assert!(!p.is_long_context(&usage_of(&[(TokenKind::input(), 1000)])));
        assert!(p.is_long_context(&usage_of(&[(TokenKind::input(), 1001)])));
        assert!(p.is_long_context(&usage_of(&[
            (TokenKind::input(), 1),
            (TokenKind::input_cache_read(), 1000),
        ])));
        assert!(!p.is_long_context(&TokenUsage::default()));
    }

    /// 長い prompt の単価を持たない表では、どれだけ長くても切り替わらない。
    #[test]
    fn a_flat_price_is_never_long_context() {
        let flat = Pricing {
            long_context: None,
            ..tiered()
        };
        assert!(!flat.is_long_context(&usage_of(&[(TokenKind::input(), u64::MAX / 2)])));
    }

    /// 高い側に当たった 1 本は、全区分が高い単価になる。
    ///
    /// cache read が prompt の大半でも、output でも、例外なく高い側
    /// (「a request over the threshold pays the higher prices even when part of
    /// its prompt is a cache hit」)。1h の内訳の宣言も高い側で効く。
    #[test]
    fn a_long_request_pays_the_higher_price_on_every_kind() {
        let p = tiered();
        let usage = usage_of(&[
            (TokenKind::input(), 1_000_000),
            (TokenKind::output(), 1_000_000),
            (TokenKind::input_cache_creation(), 1_000_000),
            (TokenKind::input_cache_creation_1h(), 400_000),
            (TokenKind::input_cache_read(), 1_000_000),
        ]);
        assert!(p.is_long_context(&usage));
        // input $10 + output $50 + 5 分 write 60 万 x $12.5 + 1h 40 万 x $20 + read $1。
        assert_eq!(p.cost(&usage, &usage), 10.0 + 50.0 + 7.5 + 8.0 + 1.0);
        // 同じ usage を安い側で課金すると 1/10 (1 + 5 + 0.75 + 0.8 + 0.1)。
        assert_eq!(p.cost(&usage, &TokenUsage::default()), 7.65);
    }

    /// 何本分かの和は、長い 1 本の分 (内数) だけを高い単価で課金する。
    ///
    /// 和の prompt はしきい値を大きく超えていても、それは安い 1 本の積み重ね。
    /// 和で判定すると、日次の集計を読むたびに安い 1 本が高い単価に化ける。
    #[test]
    fn a_sum_is_split_by_which_requests_were_long() {
        let p = tiered();
        // 安い 1 本 (input 100 万) と、長い 1 本 (input 200 万) を足した和。
        let long = usage_of(&[(TokenKind::input(), 2_000_000)]);
        let total = usage_of(&[(TokenKind::input(), 3_000_000)]);
        assert_eq!(p.cost(&total, &long), 1.0 + 20.0);
        // 長い 1 本が無ければ、和がどれだけ大きくても安い側。
        assert_eq!(p.cost(&total, &TokenUsage::default()), 3.0);
    }

    /// 単価表から長い prompt の単価が消えたら、分けて積んであった分も今の表で
    /// 課金する。
    ///
    /// 額は閲覧のたびに今の表で計算する (改定は過去日にも遡って効く)。
    #[test]
    fn a_long_share_falls_back_to_the_flat_price() {
        let flat = Pricing {
            long_context: None,
            ..tiered()
        };
        let long = usage_of(&[(TokenKind::input(), 2_000_000)]);
        let total = usage_of(&[(TokenKind::input(), 3_000_000)]);
        assert_eq!(flat.cost(&total, &long), 3.0);
    }

    /// 内数として分けた分を引いた残り。引ききった区分は落ち、負にはならない。
    #[test]
    fn without_subtracts_a_share_kind_by_kind() {
        let total = usage_of(&[(TokenKind::input(), 10), (TokenKind::output(), 5)]);
        let share = usage_of(&[(TokenKind::input(), 10), (TokenKind::output(), 7)]);
        assert_eq!(total.without(&share), TokenUsage::default());
        assert_eq!(
            total.without(&usage_of(&[(TokenKind::input(), 4)])),
            usage_of(&[(TokenKind::input(), 6), (TokenKind::output(), 5)])
        );
    }
}
