//! モデルごとの単価表 (USD / 100 万トークン)。
//!
//! # なぜ preset の側にあるか
//!
//! 単価はモデルを出している upstream が決める事実で、集計の器 ([`crate::stats`])
//! の関心ではない。core が規定するのは「読み出しのたびに換算する」形だけで、
//! どのモデルにいくら掛かるかは答えた provider が知っている (DR-0014 §4)。
//!
//! 表を preset ごとに割らず 1 枚にしてあるのは、**行の鍵がモデル名**だから。
//! 素通しの経路 ([`super::relay`]) は転送先が扱うモデルを何でも運ぶので、
//! 束ね方ごとに表を分けると同じ行を写すことになる。
//!
//! # なぜソースに埋め込むか
//!
//! 単価は「gateway を動かす人が決める設定」ではなく「upstream が決める事実」。
//! config に置くと、値を書かない限りコストが出ない・人によって違う値が入る、の
//! 両方が起きる。事実はソースに 1 本持ち、改定はこのファイルの変更として残す。
//!
//! # 保守のしかた
//!
//! 単価が改定されたら [`TABLE`] の当該行の数字だけ直す。過去日の記録は
//! トークン数しか持たず、コストは**閲覧のたびに計算する** (DR-0011) ので、
//! 直した値が過去日にも遡って効く。当時の単価で見たいという要求は無い。
//!
//! モデルを足すときは行を 1 つ増やす。`patterns` には呼び名と日付付きの形の
//! 両方を書く (`claude-haiku-4-5` と `claude-haiku-4-5-20251001` は同じ単価)。
//! **表に無いモデルはコストを出さない** — 推測した数字を出すくらいなら、
//! 欄ごと無い方がよい。
//!
//! # 行が区分の名前を持つ
//!
//! 1 行がそのまま「どの区分にいくら掛かるか」の表 ([`Pricing`]) になる。列を
//! 固定した形にすると、区分の増える provider (reasoning を別立てで課金する等)
//! を足すときに表の形から直すことになる (DR-0014 §4)。
//!
//! 並べる区分は**互いに重ならないもの**だけにする。合計は行に挙げた区分の
//! 足し算なので、親区分とその内訳を両方書くと二重に課金される。
//!
//! 例外は行の第 3 引数に親を宣言した内訳で、こちらは親と一緒に並べてよい。
//! 親は内訳を引いた残りだけを負担する ([`Pricing::cost`])。単価の違う内訳を、
//! 内訳の届かない記録との互換を保ったまま課金するための逃げ道なので、
//! **単価が親と同じ内訳は書かない** — 書かなければ親が全量を負担して同じ額になる。
//!
//! 宣言が**行ごと**なのは、同じ綴りの区分でも upstream によって内数かどうかが
//! 違うため。Anthropic の `input_tokens` はキャッシュ分を含まないが、OpenAI の
//! それは cached も cache write も含む総数 ([`OPENAI_REFINEMENTS`])。
//!
//! # 倍率でなく実値で持つ
//!
//! Anthropic の cache write (5 分) は input の 1.25 倍、cache read は 0.1 倍だが、
//! 倍率としてではなく計算済みの実値を書く。倍率をコードに埋めると、倍率の違う
//! upstream (Anthropic の 1 時間 TTL は 2 倍、OpenAI に TTL 別の値付けは無い) を
//! 足したときに表とコードの両方を直すことになる。

use crate::metering::{Pricing, TokenKind};
use crate::pattern;

// 表を読みやすくするための別名。指しているのは core の区分の綴り。
const INPUT: &str = TokenKind::INPUT_NAME;
const OUTPUT: &str = TokenKind::OUTPUT_NAME;
const CACHE_WRITE: &str = TokenKind::INPUT_CACHE_CREATION_NAME;
const CACHE_WRITE_1H: &str = TokenKind::INPUT_CACHE_CREATION_1H_NAME;
const CACHE_READ: &str = TokenKind::INPUT_CACHE_READ_NAME;

/// Anthropic の内訳と親。
///
/// 1 時間キャッシュ書き込みは 5 分のものより高い (input の 2 倍 / 1.25 倍) が、
/// upstream の合計 (`cache_creation_input_tokens`) には両方が入っている。親を
/// 宣言しておくと、内訳の届いた分だけが親から引かれる。
///
/// 5 分の内訳 ([`TokenKind::INPUT_CACHE_CREATION_5M_NAME`]) は単価が親と同じ
/// なので挙げない。観測値としては残り、課金は親が受け持つ。
///
/// キャッシュ書き込み・読み出しは `input_tokens` の外数なので、親は宣言しない。
static ANTHROPIC_REFINEMENTS: &[(&str, &str)] = &[(CACHE_WRITE_1H, CACHE_WRITE)];

/// OpenAI の内訳と親。
///
/// `usage.input_tokens` は**総数**で、`input_tokens_details` の `cached_tokens`
/// と `cache_write_tokens` はその内数 (2026-09-08 確認 / prompt caching guide の
/// 費用計算例が `inputTokens - cachedTokens - cacheWriteTokens` で普通の入力を
/// 出している)。3 つを並べて足すと、キャッシュ分を 2 度課金することになる。
static OPENAI_REFINEMENTS: &[(&str, &str)] = &[(CACHE_READ, INPUT), (CACHE_WRITE, INPUT)];

/// 単価表の 1 行。`patterns` のどれかに当たれば `rates` を使う。
struct Row {
    patterns: &'static [&'static str],
    /// 課金する区分と、その 100 万トークンあたりの USD。
    rates: &'static [(&'static str, f64)],
    /// 内訳区分 → その値を含んでいる親区分。
    refinements: &'static [(&'static str, &'static str)],
}

const fn row(
    patterns: &'static [&'static str],
    rates: &'static [(&'static str, f64)],
    refinements: &'static [(&'static str, &'static str)],
) -> Row {
    Row {
        patterns,
        rates,
        refinements,
    }
}

/// 単価表。上から順に見て、最初に当たった行を使う。
///
/// 出典と確認日はモデル群ごとに脚注で示す。数字を直したら確認日も直す。
static TABLE: &[Row] = &[
    // --- ChatGPT subscription
    // サブスク経路には request ごとの請求額が無いので参考値は 0。reasoning は
    // output の内数であり、独立した課金軸へは載せない。
    // TODO: platform API の課金経路を追加するときは、その preset 専用表へ実単価を置く。
    row(
        &[
            "gpt-5.1",
            "gpt-5.1-codex-*",
            "gpt-5.2",
            "gpt-5.2-codex*",
            "gpt-5.3-codex*",
            "gpt-5.4",
            "codex-*",
        ],
        &[(INPUT, 0.0), (OUTPUT, 0.0), (CACHE_READ, 0.0)],
        OPENAI_REFINEMENTS,
    ),
    // --- Anthropic (2026-07-31 確認 / claude-api skill の Current Models 表)
    //     cache write = input x1.25 (5m TTL) / x2 (1h TTL)、cache read = input x0.1
    //     (1h の倍率は 2026-09-02 確認 / prompt-caching doc)。input はキャッシュ分を
    //     含まないので重ならない。1h だけは cache write の内数で、
    //     [`ANTHROPIC_REFINEMENTS`] が親を宣言している。
    // Fable 5.2 / Mythos 5.2 は 5.1 より安く、cache read は 5.1 と同じく 0.025 倍
    // ($0.20/MTok)。5 系の glob より前に置いて先に当てる (2026-11-10 確認 / pricing doc)。
    row(
        &[
            "claude-fable-5-2",
            "claude-fable-5-2-*",
            "claude-mythos-5-2",
            "claude-mythos-5-2-*",
        ],
        &[
            (INPUT, 8.0),
            (OUTPUT, 40.0),
            (CACHE_WRITE, 10.0),
            (CACHE_WRITE_1H, 16.0),
            (CACHE_READ, 0.2),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    // Fable 5.1 / Mythos 5.1 は cache read だけ 0.025 倍 ($0.25/MTok)。
    // 5 系の glob より前に置いて先に当てる (2026-09-02 確認 / prompt-caching doc)。
    row(
        &[
            "claude-fable-5-1",
            "claude-fable-5-1-*",
            "claude-mythos-5-1",
            "claude-mythos-5-1-*",
        ],
        &[
            (INPUT, 10.0),
            (OUTPUT, 50.0),
            (CACHE_WRITE, 12.5),
            (CACHE_WRITE_1H, 20.0),
            (CACHE_READ, 0.25),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-fable-5", "claude-fable-5-*"],
        &[
            (INPUT, 10.0),
            (OUTPUT, 50.0),
            (CACHE_WRITE, 12.5),
            (CACHE_WRITE_1H, 20.0),
            (CACHE_READ, 1.0),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-mythos-5", "claude-mythos-5-*"],
        &[
            (INPUT, 10.0),
            (OUTPUT, 50.0),
            (CACHE_WRITE, 12.5),
            (CACHE_WRITE_1H, 20.0),
            (CACHE_READ, 1.0),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    // Opus 5.6 / 5.5 は 5 より安く、cache read は input の 0.05 倍 ($0.20/MTok。5 は
    // 0.1 倍)。5 系の glob より前に自分の行を持つ。glob に飲まれると 5 の単価で
    // 見積もり、gap detection も新モデルを名指しできない (2026-12-22 確認 / pricing doc)。
    row(
        &[
            "claude-opus-5-6",
            "claude-opus-5-6-*",
            "claude-opus-5-5",
            "claude-opus-5-5-*",
        ],
        &[
            (INPUT, 4.0),
            (OUTPUT, 20.0),
            (CACHE_WRITE, 5.0),
            (CACHE_WRITE_1H, 8.0),
            (CACHE_READ, 0.2),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-opus-5", "claude-opus-5-*"],
        &[
            (INPUT, 5.0),
            (OUTPUT, 25.0),
            (CACHE_WRITE, 6.25),
            (CACHE_WRITE_1H, 10.0),
            (CACHE_READ, 0.5),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-opus-4-8", "claude-opus-4-8-*"],
        &[
            (INPUT, 5.0),
            (OUTPUT, 25.0),
            (CACHE_WRITE, 6.25),
            (CACHE_WRITE_1H, 10.0),
            (CACHE_READ, 0.5),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-opus-4-7", "claude-opus-4-7-*"],
        &[
            (INPUT, 5.0),
            (OUTPUT, 25.0),
            (CACHE_WRITE, 6.25),
            (CACHE_WRITE_1H, 10.0),
            (CACHE_READ, 0.5),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-opus-4-6", "claude-opus-4-6-*"],
        &[
            (INPUT, 5.0),
            (OUTPUT, 25.0),
            (CACHE_WRITE, 6.25),
            (CACHE_WRITE_1H, 10.0),
            (CACHE_READ, 0.5),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    // Sonnet 5.6 / 5.5 は input・output・cache write が 5 と同額で、cache read だけ
    // input の 0.05 倍 ($0.10/MTok。5 は 0.1 倍の $0.20)。5 系の glob より前に自分の
    // 行を持つ。glob に飲まれると cache read を 2 倍で見積もり、gap detection も
    // 新モデルを名指しできない (2026-12-22 確認 / pricing doc)。
    row(
        &[
            "claude-sonnet-5-6",
            "claude-sonnet-5-6-*",
            "claude-sonnet-5-5",
            "claude-sonnet-5-5-*",
        ],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_WRITE_1H, 4.0),
            (CACHE_READ, 0.1),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    // Sonnet 5 の $2/$10 は標準価格 (pricing doc の脚注: 2026-09-01 の $3/$15 への
    // 改定は行われない。2026-09-29 確認)。
    row(
        &["claude-sonnet-5", "claude-sonnet-5-*"],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_WRITE_1H, 4.0),
            (CACHE_READ, 0.2),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-sonnet-4-6", "claude-sonnet-4-6-*"],
        &[
            (INPUT, 3.0),
            (OUTPUT, 15.0),
            (CACHE_WRITE, 3.75),
            (CACHE_WRITE_1H, 6.0),
            (CACHE_READ, 0.3),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    row(
        &["claude-haiku-4-5", "claude-haiku-4-5-*"],
        &[
            (INPUT, 1.0),
            (OUTPUT, 5.0),
            (CACHE_WRITE, 1.25),
            (CACHE_WRITE_1H, 2.0),
            (CACHE_READ, 0.1),
        ],
        ANTHROPIC_REFINEMENTS,
    ),
    // --- OpenAI gpt-6 / gpt-5.6 系
    //     (2026-09-08 確認 / developers.openai.com/api/docs/pricing の Standard 表)
    //     Standard tier・短コンテキストの値。長コンテキスト (272K 超入力) は
    //     別料金だが、応答からは判別できないので採らない。reasoning は output に
    //     含めて請求されるので、別区分では課金しない。
    //     cache write は gpt-5.6 世代から課金され、input の 1.25 倍
    //     (prompt caching guide: "For GPT-5.6 and later, cache writes cost 1.25x
    //     the standard, uncached input-token rate")。cache read は 0.1 倍。
    //     3 つとも `input_tokens` の内数なので [`OPENAI_REFINEMENTS`] が親を宣言する。
    row(
        &["gpt-6-astra", "gpt-6-astra-*"],
        &[
            (INPUT, 10.0),
            (OUTPUT, 50.0),
            (CACHE_WRITE, 12.5),
            (CACHE_READ, 1.0),
        ],
        OPENAI_REFINEMENTS,
    ),
    // gpt-6.1-sol は 2026-09-30 確認 (changelog 2026-09-29 公開)。cache read が gpt-6-sol の半額。
    row(
        &["gpt-6.1-sol", "gpt-6.1-sol-*"],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.1),
        ],
        OPENAI_REFINEMENTS,
    ),
    // gpt-6 の sol / luna は 2026-09-23 確認 (同じ Standard 表)。導入価格の断りは無い。
    row(
        &["gpt-6-sol", "gpt-6-sol-*"],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.2),
        ],
        OPENAI_REFINEMENTS,
    ),
    row(
        &["gpt-6-luna", "gpt-6-luna-*"],
        &[
            (INPUT, 0.1),
            (OUTPUT, 0.5),
            (CACHE_WRITE, 0.125),
            (CACHE_READ, 0.01),
        ],
        OPENAI_REFINEMENTS,
    ),
    // sol の $4/$20 は 2026-11-21 まで案内されている導入価格。通常価格は公表が
    // 無く、表に置ける事実がこれしかない (推測した数字は置かない)。期限が来たら
    // 改定を確認する。
    row(
        &["gpt-5.6-sol", "gpt-5.6-sol-*"],
        &[
            (INPUT, 4.0),
            (OUTPUT, 20.0),
            (CACHE_WRITE, 5.0),
            (CACHE_READ, 0.4),
        ],
        OPENAI_REFINEMENTS,
    ),
    row(
        &["gpt-5.6-terra", "gpt-5.6-terra-*"],
        &[
            (INPUT, 2.0),
            (OUTPUT, 12.0),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.2),
        ],
        OPENAI_REFINEMENTS,
    ),
    row(
        &["gpt-5.6-luna", "gpt-5.6-luna-*"],
        &[
            (INPUT, 0.2),
            (OUTPUT, 1.2),
            (CACHE_WRITE, 0.25),
            (CACHE_READ, 0.02),
        ],
        OPENAI_REFINEMENTS,
    ),
];

/// モデル名に対応する単価。表に無ければ `None`。
pub fn for_model(model: &str) -> Option<Pricing> {
    let row = TABLE
        .iter()
        .find(|row| pattern::matches_any(row.patterns, model))?;
    let rates: std::collections::BTreeMap<_, _> = row
        .rates
        .iter()
        .map(|(kind, usd)| (TokenKind::new(*kind), *usd))
        .collect();
    Some(Pricing {
        // 宣言は単価の有無で絞らずに全部渡す。課金は単価のある内訳だけを引き
        // ([`Pricing::cost`])、閲覧は全部を引いて数え方を揃える
        // ([`Pricing::exclusive`])。
        refines: row
            .refinements
            .iter()
            .map(|(child, parent)| (TokenKind::new(*child), TokenKind::new(*parent)))
            .collect(),
        rates,
    })
}

/// 単価表に目を通したほうがよいモデル。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap<'a> {
    pub model: &'a str,
    pub kind: GapKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GapKind {
    /// どの行にも当たらない。コストが出ない。
    Unpriced,
    /// 世代の行の `*` に飲まれている。当たった `patterns` の 1 つを持つ。
    Absorbed { pattern: &'static str },
}

impl std::fmt::Display for Gap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            GapKind::Unpriced => write!(f, "{}: no row in the price table", self.model),
            GapKind::Absorbed { pattern } => write!(
                f,
                "{}: no row of its own; `{pattern}` prices it as the older generation",
                self.model
            ),
        }
    }
}

/// 単価表と突き合わせて、目を通したほうがよいモデルを挙げる。
///
/// 見るのは 2 つ。
///
/// 1. **行が無い**。[`for_model`] が `None` を返すモデルは、動かしてもコストの
///    欄が出ない。
/// 2. **世代の行に飲まれている**。表の書き方は「呼び名と日付付きの形の両方を
///    書く」なので、`<呼び名>-*` は**日付付きの形だけ**を拾うつもりで置いてある
///    (モジュールの doc 参照)。同じ行に呼び名そのものがあるのに、`*` が日付
///    以外を飲んでいたら、それは別のモデルが旧世代の単価で計算されている。
///    Fable 5.1 が `claude-fable-5-*` に飲まれて cache read を 4 倍で見積もって
///    いたのがこの形。
///
/// 呼び名を持たない広い行 (`codex-*` のように、狙って何でも拾う行) は 2 の
/// 対象にしない。飲むのが仕事なので、当たっただけでは誤りと言えない。
pub fn gaps<'a, I: IntoIterator<Item = &'a str>>(models: I) -> Vec<Gap<'a>> {
    let mut found: Vec<Gap<'a>> = Vec::new();
    for model in models {
        if found.iter().any(|gap| gap.model == model) {
            continue;
        }
        let Some(row) = TABLE
            .iter()
            .find(|row| pattern::matches_any(row.patterns, model))
        else {
            found.push(Gap {
                model,
                kind: GapKind::Unpriced,
            });
            continue;
        };
        // 呼び名そのもので当たっているなら、その行はこのモデルのために書かれている。
        if row.patterns.contains(&model) {
            continue;
        }
        if let Some(pattern) = row
            .patterns
            .iter()
            .find(|p| absorbs_a_non_dated_name(p, row.patterns, model))
        {
            found.push(Gap {
                model,
                kind: GapKind::Absorbed { pattern },
            });
        }
    }
    found
}

/// `pattern` が「呼び名 + 日付付き」の対の後者で、日付でないものを飲んでいるか。
fn absorbs_a_non_dated_name(pattern: &str, siblings: &[&str], model: &str) -> bool {
    let Some(plain) = pattern.strip_suffix("-*") else {
        return false;
    };
    // 同じ行に呼び名が無ければ、狙って広く書いた行。飲むのが仕事。
    if !siblings.contains(&plain) {
        return false;
    }
    let Some(suffix) = model.strip_prefix(plain).and_then(|s| s.strip_prefix('-')) else {
        return false;
    };
    !is_a_date(suffix)
}

/// 日付付きの形の日付部分か (`claude-haiku-4-5-20251001` の `20251001`)。
fn is_a_date(suffix: &str) -> bool {
    suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metering::TokenUsage;

    /// その区分の単価。表に載っていない区分は `None`。
    fn rate(model: &str, kind: &TokenKind) -> Option<f64> {
        for_model(model)?.rates.get(kind).copied()
    }

    /// 1 区分だけ使った usage。
    fn usage(kind: TokenKind, count: u64) -> TokenUsage {
        let mut usage = TokenUsage::default();
        usage.set(kind, count);
        usage
    }

    /// 呼び名がそのまま当たる。
    #[test]
    fn a_plain_name_matches() {
        assert_eq!(rate("claude-opus-5", &TokenKind::input()), Some(5.0));
        assert_eq!(rate("claude-fable-5", &TokenKind::output()), Some(50.0));
        // 5.1 は cache read だけ安い。5 系の glob に飲まれない。
        assert_eq!(
            rate("claude-fable-5-1", &TokenKind::input_cache_read()),
            Some(0.25)
        );
        assert_eq!(
            rate("claude-fable-5", &TokenKind::input_cache_read()),
            Some(1.0)
        );
        assert_eq!(rate("claude-fable-5-1", &TokenKind::output()), Some(50.0));
        assert_eq!(rate("gpt-5.6-luna", &TokenKind::output()), Some(1.2));
        assert_eq!(rate("gpt-6-sol", &TokenKind::output()), Some(10.0));
        assert_eq!(
            rate("gpt-6.1-sol", &TokenKind::input_cache_read()),
            Some(0.1)
        );
        assert_eq!(rate("gpt-6-luna", &TokenKind::input()), Some(0.1));
    }

    /// Opus 5.6 / 5.5 は 5 系の glob に飲まれず、自分の安い単価を持つ。
    ///
    /// 公式の pricing 表 (2026-12-22 確認) では Opus 5.6 と 5.5 は同額で、input $4・
    /// 5 分 cache write $5・1 時間 cache write $8・cache read $0.20・output $20。
    /// cache read は input の 0.05 倍で、5 の 0.1 倍 ($0.50) とは違う。`claude-opus-5-*`
    /// に飲まれると全区分を 5 の単価で見積もるので、5.6 は gap として挙がってはならない。
    #[test]
    fn opus_5_6_and_5_5_are_cheaper_than_opus_5() {
        for model in ["claude-opus-5-6", "claude-opus-5-5"] {
            assert_eq!(rate(model, &TokenKind::input()), Some(4.0), "{model}");
            assert_eq!(rate(model, &TokenKind::output()), Some(20.0), "{model}");
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation()),
                Some(5.0),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation_1h()),
                Some(8.0),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_read()),
                Some(0.2),
                "{model}"
            );
        }
        // 日付付きの形も同じ行に当たる (呼び名と日付付きの両方を書く表の約束)。
        assert_eq!(
            for_model("claude-opus-5-6-20261221"),
            for_model("claude-opus-5-6")
        );
        // 5 は従来どおり。
        assert_eq!(rate("claude-opus-5", &TokenKind::input()), Some(5.0));
        assert_eq!(
            rate("claude-opus-5", &TokenKind::input_cache_read()),
            Some(0.5)
        );
        assert_eq!(gaps(["claude-opus-5-6", "claude-opus-5-5"]), vec![]);
    }

    /// Fable 5.2 / Mythos 5.2 は 5 系の glob に飲まれず、5.1 より安い自分の行に当たる。
    #[test]
    fn fable_5_2_has_its_own_row_cheaper_than_5_1() {
        for model in ["claude-fable-5-2", "claude-mythos-5-2"] {
            assert_eq!(rate(model, &TokenKind::input()), Some(8.0));
            assert_eq!(rate(model, &TokenKind::output()), Some(40.0));
            assert_eq!(rate(model, &TokenKind::input_cache_creation()), Some(10.0));
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation_1h()),
                Some(16.0)
            );
            assert_eq!(rate(model, &TokenKind::input_cache_read()), Some(0.2));
        }
        assert_eq!(rate("claude-fable-5-1", &TokenKind::output()), Some(50.0));
        assert_eq!(gaps(["claude-fable-5-2", "claude-mythos-5-2"]), vec![]);
    }

    /// Sonnet 5.6 / 5.5 は 5 系の glob ではなく自分の行に当たり、cache read だけ 5 より安い。
    ///
    /// 公式の pricing 表 (2026-12-22 確認) では Sonnet 5.6 と 5.5 は同額で、input $2・
    /// 5 分 cache write $2.50・1 時間 cache write $4・output $10 は Sonnet 5 と同じ。
    /// 違うのは cache read で、脚注「Cache hits and refreshes on ... Claude Sonnet 5.6,
    /// and Claude Sonnet 5.5 are priced at 0.05x the base input price」のとおり $0.10。
    /// Sonnet 5 は 0.1 倍の $0.20 のまま。`claude-sonnet-5-*` に飲まれると cache read を
    /// 2 倍で見積もるので、5.6 は gap として挙がってはならない。
    #[test]
    fn sonnet_5_6_and_5_5_have_their_own_row_with_cheaper_cache_read() {
        for model in ["claude-sonnet-5-6", "claude-sonnet-5-5"] {
            assert_eq!(rate(model, &TokenKind::input()), Some(2.0), "{model}");
            assert_eq!(rate(model, &TokenKind::output()), Some(10.0), "{model}");
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation()),
                Some(2.5),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation_1h()),
                Some(4.0),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_read()),
                Some(0.1),
                "{model}"
            );
        }
        assert_eq!(
            for_model("claude-sonnet-5-6-20261221"),
            for_model("claude-sonnet-5-6")
        );
        assert_eq!(rate("claude-sonnet-5", &TokenKind::input()), Some(2.0));
        assert_eq!(
            rate("claude-sonnet-5", &TokenKind::input_cache_read()),
            Some(0.2)
        );
        assert_eq!(gaps(["claude-sonnet-5-6", "claude-sonnet-5-5"]), vec![]);
    }

    /// 日付付きの形も同じ行に当たる。
    #[test]
    fn a_dated_name_matches_the_same_row() {
        let plain = for_model("claude-haiku-4-5").unwrap();
        let dated = for_model("claude-haiku-4-5-20251001").unwrap();
        assert_eq!(plain, dated);
    }

    /// 前方一致で隣のモデルを巻き込まない。
    #[test]
    fn a_near_miss_does_not_match() {
        // `claude-opus-5*` と書いていたら 50 も拾ってしまう。
        assert!(for_model("claude-opus-50").is_none());
        assert_ne!(
            for_model("claude-opus-5").unwrap(),
            for_model("claude-haiku-4-5").unwrap()
        );
    }

    /// 知らないモデルは `None`。推測した単価を返さない。
    #[test]
    fn an_unknown_model_has_no_rates() {
        assert!(for_model("some-other-model").is_none());
        assert!(for_model("").is_none());
        // 予約名 (認証情報を持たない経路) もモデルではないので当たらない。
        assert!(for_model(crate::stats::NO_CREDENTIAL).is_none());
    }

    /// 行の無いモデルが挙がる。
    #[test]
    fn a_model_with_no_row_is_named() {
        assert_eq!(
            gaps(["claude-opus-5", "some-local-model"]),
            vec![Gap {
                model: "some-local-model",
                kind: GapKind::Unpriced,
            }]
        );
    }

    /// 世代の `*` に飲まれたモデルが挙がる。Fable 5.1 が踏んだ形。
    #[test]
    fn a_model_absorbed_by_an_older_generation_is_named() {
        assert_eq!(
            gaps(["claude-opus-5-1"]),
            vec![Gap {
                model: "claude-opus-5-1",
                kind: GapKind::Absorbed {
                    pattern: "claude-opus-5-*",
                },
            }],
            "5-1 は 5 の行に当たるが、5 の単価でよいとは限らない"
        );
        // 5.1 は自分の行を持つので挙がらない。これが直したあとの姿。
        assert_eq!(gaps(["claude-fable-5-1"]), vec![]);
    }

    /// 日付付きの形は飲まれたのではなく、そう書いてある。
    #[test]
    fn a_dated_name_is_not_a_gap() {
        assert_eq!(gaps(["claude-haiku-4-5-20251001"]), vec![]);
    }

    /// 呼び名を持たない広い行は、当たっただけでは誤りにしない。
    #[test]
    fn a_deliberately_broad_row_absorbs_by_design() {
        assert_eq!(gaps(["codex-mini-latest", "gpt-5.1-codex-max"]), vec![]);
    }

    /// 表に載っているモデルだけなら何も挙がらない。
    #[test]
    fn a_fully_described_list_is_empty() {
        assert_eq!(
            gaps([
                "claude-opus-5",
                "claude-sonnet-5",
                "claude-haiku-4-5",
                "claude-fable-5",
                "claude-fable-5-1",
                "claude-opus-5-5",
                "claude-opus-5-6",
                "claude-sonnet-5-5",
                "claude-sonnet-5-6",
                "gpt-5.6-luna",
                "gpt-6-sol",
                "gpt-6-luna",
            ]),
            vec![]
        );
    }

    /// 同じ名前が 2 つの経路から来ても 1 度だけ挙げる。
    #[test]
    fn a_repeated_model_is_named_once() {
        assert_eq!(gaps(["unknown", "unknown"]).len(), 1);
    }

    /// 表に挙げた区分がそれぞれ掛かる。
    #[test]
    fn every_listed_kind_is_applied() {
        let p = for_model("claude-opus-5").unwrap();
        // input 100 万 = $5、output 100 万 = $25、
        // cache write 100 万 = $6.25、cache read 100 万 = $0.5。
        assert_eq!(p.cost(&usage(TokenKind::input(), 1_000_000)), 5.0);
        assert_eq!(p.cost(&usage(TokenKind::output(), 1_000_000)), 25.0);
        assert_eq!(
            p.cost(&usage(TokenKind::input_cache_creation(), 1_000_000)),
            6.25
        );
        assert_eq!(
            p.cost(&usage(TokenKind::input_cache_read(), 1_000_000)),
            0.5
        );

        let mut all = TokenUsage::default();
        for kind in [
            TokenKind::input(),
            TokenKind::output(),
            TokenKind::input_cache_creation(),
            TokenKind::input_cache_read(),
        ] {
            all.set(kind, 1_000_000);
        }
        assert_eq!(p.cost(&all), 36.75);
    }

    /// OpenAI 行ではキャッシュ分が `input` の内数。親から引いて 1 度だけ課金する。
    #[test]
    fn openai_cache_kinds_are_part_of_the_input_total() {
        let p = for_model("gpt-5.6-sol").unwrap();
        let mut observed = TokenUsage::default();
        observed.set(TokenKind::input(), 1_000_000);
        observed.set(TokenKind::input_cache_read(), 300_000);
        observed.set(TokenKind::input_cache_creation(), 200_000);

        // 普通の入力 50 万 x $4 + read 30 万 x $0.4 + write 20 万 x $5。
        assert_eq!(p.cost(&observed), 2.0 + 0.12 + 1.0);
    }

    /// cache write の届かない記録でも、cached の分だけは引かれる。
    ///
    /// 内訳を読んでいなかった頃の記録 (`input` = 総数、`cache_read` だけ) が、
    /// 閲覧時計算 (DR-0011) で正しい額になる。
    #[test]
    fn an_older_openai_record_still_subtracts_its_cached_share() {
        let p = for_model("gpt-5.6-sol").unwrap();
        let mut observed = TokenUsage::default();
        observed.set(TokenKind::input(), 1_000_000);
        observed.set(TokenKind::input_cache_read(), 300_000);

        assert_eq!(p.cost(&observed), 2.8 + 0.12);
    }

    /// Anthropic 行の `input` はキャッシュ分を含まない。引かずに足す。
    #[test]
    fn anthropic_cache_kinds_stand_beside_the_input_total() {
        let p = for_model("claude-opus-5").unwrap();
        let mut observed = TokenUsage::default();
        observed.set(TokenKind::input(), 1_000_000);
        observed.set(TokenKind::input_cache_read(), 1_000_000);

        assert_eq!(p.cost(&observed), 5.5);
    }

    /// 表に無い区分は課金に入らない。
    ///
    /// provider が固有の内訳を残しても、単価を書いていない限り合計は動かない。
    #[test]
    fn an_unlisted_kind_costs_nothing() {
        let p = for_model("claude-opus-5").unwrap();
        assert_eq!(
            p.cost(&usage(TokenKind::new("input.audio"), 1_000_000)),
            0.0
        );
        assert_eq!(
            p.cost(&usage(TokenKind::output_reasoning(), 1_000_000)),
            0.0,
            "reasoning is billed as part of output, not separately"
        );
    }

    /// 0 トークンは 0 ドル (`None` ではない)。使っていない行も欄は出る。
    #[test]
    fn zero_tokens_cost_zero() {
        assert_eq!(
            for_model("claude-opus-5")
                .unwrap()
                .cost(&TokenUsage::default()),
            0.0
        );
    }

    /// 端数は小数第 6 位で切り揃える。浮動小数の末尾で試験が揺れないように。
    #[test]
    fn the_result_is_rounded() {
        let p = for_model("claude-haiku-4-5").unwrap();
        // 1 トークンは $0.000001。
        assert_eq!(p.cost(&usage(TokenKind::input(), 1)), 0.000_001);
        // 丸めの下に落ちる分は 0 になる (cache read 1 トークン = $0.0000001)。
        assert_eq!(p.cost(&usage(TokenKind::input_cache_read(), 1)), 0.0);
    }
}
