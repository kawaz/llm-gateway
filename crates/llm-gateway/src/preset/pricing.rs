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
//! # prompt の長さで単価が変わる行
//!
//! 1 本の prompt (cache の読み書きを含む入力の全量) がしきい値を超えると全区分
//! の単価が上がるモデルがある。その行は `Row::over` でしきい値と高い側の
//! 単価を足す。判定は 1 本ごとで、集計は積むときに超えた 1 本の分を内数として
//! 分けておく ([`crate::stats::Counters::long_context`])。額は今までどおり閲覧の
//! たびに計算するので、単価の改定は過去日にも遡って効く。しきい値の改定は
//! 遡らない (どちらの側に積んだかは積んだ時点の表で決まる)。
//!
//! # 倍率でなく実値で持つ
//!
//! Anthropic の cache write (5 分) は input の 1.25 倍、cache read は 0.1 倍だが、
//! 倍率としてではなく計算済みの実値を書く。倍率をコードに埋めると、倍率の違う
//! upstream (Anthropic の 1 時間 TTL は 2 倍、OpenAI の 12 時間 TTL は 2.5 倍) を
//! 足したときに表とコードの両方を直すことになる。

use crate::metering::{LongContext, Pricing, TokenKind};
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

/// OpenAI の Short / Long の境目。1 本の入力がこの数を超えると Long の単価。
///
/// 料金表の規則 (2026-12-22 確認): "use Short for requests with up to 272,000
/// input tokens, including cached input. Above 272,000 input tokens, Long rates
/// apply to all input and output tokens in that request"。数える入力は
/// `input_tokens` の総数で、cache write もその内数 ("Input tokens are either
/// Input, Cached Input, or Cache Write")。
const OPENAI_LONG_PROMPT: u64 = 272_000;

/// 単価表の 1 行。`patterns` のどれかに当たれば `rates` を使う。
struct Row {
    patterns: &'static [&'static str],
    /// 課金する区分と、その 100 万トークンあたりの USD。
    rates: &'static [(&'static str, f64)],
    /// 内訳区分 → その値を含んでいる親区分。
    refinements: &'static [(&'static str, &'static str)],
    /// prompt がこの数を超えた 1 本に当てる単価。持たない行は `None`
    /// ([`Row::over`] で足す)。
    long_context: Option<(u64, &'static [(&'static str, f64)])>,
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
        long_context: None,
    }
}

impl Row {
    /// prompt が `prompt_tokens` を**超えた** 1 本に `rates` を当てる。
    ///
    /// 挙げる区分は行の `rates` と揃える。片方にしか無い区分は、その側の
    /// 1 本でだけ課金される。
    const fn over(self, prompt_tokens: u64, rates: &'static [(&'static str, f64)]) -> Row {
        Row {
            long_context: Some((prompt_tokens, rates)),
            ..self
        }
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
    // Opus 4.5 は 4.6 と同額 (2026-12-22 確認 / pricing doc)。
    row(
        &["claude-opus-4-5", "claude-opus-4-5-*"],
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
    // Haiku 5.5 は prompt の長さで単価が変わる (2026-12-22 確認 / pricing doc の
    // 「Long context pricing」)。prompt (input + cache read + cache write) が
    // 100,000 トークンを超えた 1 本は、cache 分と output も含めて全区分が 5 倍。
    // 判定は 1 本ごとで、超えた 1 本も前後の 1 本の単価は変えない。
    row(
        &["claude-haiku-5-5", "claude-haiku-5-5-*"],
        &[
            (INPUT, 0.1),
            (OUTPUT, 0.5),
            (CACHE_WRITE, 0.125),
            (CACHE_WRITE_1H, 0.2),
            (CACHE_READ, 0.01),
        ],
        ANTHROPIC_REFINEMENTS,
    )
    .over(
        100_000,
        &[
            (INPUT, 0.5),
            (OUTPUT, 2.5),
            (CACHE_WRITE, 0.625),
            (CACHE_WRITE_1H, 1.0),
            (CACHE_READ, 0.05),
        ],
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
    //     (2026-12-22 確認 / developers.openai.com/api/docs/pricing の Standard 表)
    //     reasoning は output に含めて請求されるので、別区分では課金しない。
    //     cache write は input の 1.25 倍 (30 分の寿命の値)。cache read は 0.1 倍で、
    //     gpt-6.3-astra / gpt-6.2-astra / gpt-6.2-sol / gpt-6.1-sol / gpt-6.1-terra
    //     だけ 0.05 倍。cache read と cache write は `input_tokens` の内数なので
    //     [`OPENAI_REFINEMENTS`] が親を宣言する。
    //     各列が Short / Long の 2 段で、1 本の入力 (cached input と cache write を
    //     含む `input_tokens`) が [`OPENAI_LONG_PROMPT`] を超えると、その 1 本の
    //     全区分 (output も) が Long の単価になる。`rates` が Short、`over` が Long。
    //     12 時間の cache write (input の 2.5 倍) は持たない。usage は
    //     `cache_write_tokens_details.ttl_12h_tokens` で返るが、この表を引く
    //     Codex backend の経路では 12 時間の寿命を頼めない
    //     (`prompt_cache_options` が 400 になる、2026-12-22 実測)。
    // gpt-6.3-astra と gpt-6.2-astra は同額。
    row(
        &[
            "gpt-6.3-astra",
            "gpt-6.3-astra-*",
            "gpt-6.2-astra",
            "gpt-6.2-astra-*",
        ],
        &[
            (INPUT, 8.0),
            (OUTPUT, 40.0),
            (CACHE_WRITE, 10.0),
            (CACHE_READ, 0.4),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 16.0),
            (OUTPUT, 60.0),
            (CACHE_WRITE, 20.0),
            (CACHE_READ, 0.8),
        ],
    ),
    row(
        &["gpt-6-astra", "gpt-6-astra-*"],
        &[
            (INPUT, 10.0),
            (OUTPUT, 50.0),
            (CACHE_WRITE, 12.5),
            (CACHE_READ, 1.0),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 20.0),
            (OUTPUT, 75.0),
            (CACHE_WRITE, 25.0),
            (CACHE_READ, 2.0),
        ],
    ),
    // gpt-6.2-sol と gpt-6.1-sol は同額。cache read が gpt-6-sol の半額。
    row(
        &[
            "gpt-6.2-sol",
            "gpt-6.2-sol-*",
            "gpt-6.1-sol",
            "gpt-6.1-sol-*",
        ],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.1),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 4.0),
            (OUTPUT, 15.0),
            (CACHE_WRITE, 5.0),
            (CACHE_READ, 0.2),
        ],
    ),
    row(
        &["gpt-6-sol", "gpt-6-sol-*"],
        &[
            (INPUT, 2.0),
            (OUTPUT, 10.0),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.2),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 4.0),
            (OUTPUT, 15.0),
            (CACHE_WRITE, 5.0),
            (CACHE_READ, 0.4),
        ],
    ),
    row(
        &["gpt-6.1-terra", "gpt-6.1-terra-*"],
        &[
            (INPUT, 1.0),
            (OUTPUT, 5.0),
            (CACHE_WRITE, 1.25),
            (CACHE_READ, 0.05),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 2.0),
            (OUTPUT, 7.5),
            (CACHE_WRITE, 2.5),
            (CACHE_READ, 0.1),
        ],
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
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 0.2),
            (OUTPUT, 0.75),
            (CACHE_WRITE, 0.25),
            (CACHE_READ, 0.02),
        ],
    ),
    row(
        &["gpt-5.6-sol", "gpt-5.6-sol-*"],
        &[
            (INPUT, 5.0),
            (OUTPUT, 30.0),
            (CACHE_WRITE, 6.25),
            (CACHE_READ, 0.5),
        ],
        OPENAI_REFINEMENTS,
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 10.0),
            (OUTPUT, 45.0),
            (CACHE_WRITE, 12.5),
            (CACHE_READ, 1.0),
        ],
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
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 4.0),
            (OUTPUT, 18.0),
            (CACHE_WRITE, 5.0),
            (CACHE_READ, 0.4),
        ],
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
    )
    .over(
        OPENAI_LONG_PROMPT,
        &[
            (INPUT, 0.4),
            (OUTPUT, 1.8),
            (CACHE_WRITE, 0.5),
            (CACHE_READ, 0.04),
        ],
    ),
];

/// モデル名に対応する単価。表に無ければ `None`。
pub fn for_model(model: &str) -> Option<Pricing> {
    let row = TABLE
        .iter()
        .find(|row| pattern::matches_any(row.patterns, model))?;
    let rates = |rates: &[(&str, f64)]| -> std::collections::BTreeMap<_, _> {
        rates
            .iter()
            .map(|(kind, usd)| (TokenKind::new(*kind), *usd))
            .collect()
    };
    Some(Pricing {
        // 宣言は単価の有無で絞らずに全部渡す。課金は単価のある内訳だけを引き
        // ([`Pricing::cost`])、閲覧は全部を引いて数え方を揃える
        // ([`Pricing::exclusive`])。
        refines: row
            .refinements
            .iter()
            .map(|(child, parent)| (TokenKind::new(*child), TokenKind::new(*parent)))
            .collect(),
        rates: rates(row.rates),
        long_context: row.long_context.map(|(prompt_over, long)| LongContext {
            prompt_over,
            rates: rates(long),
        }),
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
    use std::collections::BTreeMap;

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

    /// Opus 4.5 は自分の行を持ち、呼び名でも日付付きの形でも値付けされる。
    ///
    /// 公式の pricing 表 (2026-12-22 確認) では Opus 4.5 は input $5・5 分 cache write
    /// $6.25・1 時間 cache write $10・cache read $0.50・output $25 (4.6 と同額)。
    /// Anthropic の models 一覧は日付付きの `claude-opus-4-5-20251101` を返すので、
    /// その形で gap に挙がらないことも固定する。
    #[test]
    fn opus_4_5_is_priced_under_its_plain_and_dated_names() {
        for model in ["claude-opus-4-5", "claude-opus-4-5-20251101"] {
            assert_eq!(rate(model, &TokenKind::input()), Some(5.0), "{model}");
            assert_eq!(rate(model, &TokenKind::output()), Some(25.0), "{model}");
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation()),
                Some(6.25),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_creation_1h()),
                Some(10.0),
                "{model}"
            );
            assert_eq!(
                rate(model, &TokenKind::input_cache_read()),
                Some(0.5),
                "{model}"
            );
        }
        assert_eq!(
            gaps(["claude-opus-4-5", "claude-opus-4-5-20251101"]),
            vec![]
        );
    }

    /// gpt-6.1-terra は自分の行を持つ。
    ///
    /// 公式の Standard 表 (developers.openai.com/api/docs/pricing、2026-12-22 確認)
    /// の短コンテキスト (272K 以下) の値で、input $1・cached input $0.05・
    /// cache write (30 分) $1.25・output $5。他の gpt-6 系の行と同じく、cache read と
    /// cache write は `input_tokens` の内数として親を宣言する (足すと二重課金になる)。
    /// gpt-6.1-sol の行や gpt-6 系の glob に飲まれず、gap に挙がらない。
    #[test]
    fn gpt_6_1_terra_has_its_own_row() {
        let model = "gpt-6.1-terra";
        assert_eq!(rate(model, &TokenKind::input()), Some(1.0));
        assert_eq!(rate(model, &TokenKind::output()), Some(5.0));
        assert_eq!(rate(model, &TokenKind::input_cache_creation()), Some(1.25));
        assert_eq!(rate(model, &TokenKind::input_cache_read()), Some(0.05));
        assert_eq!(
            for_model(model).unwrap().refines,
            for_model("gpt-6.1-sol").unwrap().refines,
            "cached and written tokens are part of input, as on every OpenAI row"
        );
        assert_eq!(gaps([model]), vec![]);
    }

    /// OpenAI の行は公式の Standard 表の Short と Long をそのまま持つ。
    ///
    /// developers.openai.com/api/docs/pricing の Standard 表 (2026-12-22 確認、
    /// 100 万トークンあたり USD、Short / Long):
    ///
    /// | model | input | cached input | 30m write | output |
    /// |---|---|---|---|---|
    /// | gpt-6.3-astra | 8 / 16 | 0.40 / 0.80 | 10 / 20 | 40 / 60 |
    /// | gpt-6.2-astra | 8 / 16 | 0.40 / 0.80 | 10 / 20 | 40 / 60 |
    /// | gpt-6-astra | 10 / 20 | 1 / 2 | 12.50 / 25 | 50 / 75 |
    /// | gpt-6.2-sol | 2 / 4 | 0.10 / 0.20 | 2.50 / 5 | 10 / 15 |
    /// | gpt-6.1-sol | 2 / 4 | 0.10 / 0.20 | 2.50 / 5 | 10 / 15 |
    /// | gpt-6-sol | 2 / 4 | 0.20 / 0.40 | 2.50 / 5 | 10 / 15 |
    /// | gpt-6.1-terra | 1 / 2 | 0.05 / 0.10 | 1.25 / 2.50 | 5 / 7.50 |
    /// | gpt-6-luna | 0.10 / 0.20 | 0.01 / 0.02 | 0.125 / 0.25 | 0.50 / 0.75 |
    /// | gpt-5.6-sol | 5 / 10 | 0.50 / 1 | 6.25 / 12.50 | 30 / 45 |
    /// | gpt-5.6-terra | 2 / 4 | 0.20 / 0.40 | 2.50 / 5 | 12 / 18 |
    /// | gpt-5.6-luna | 0.20 / 0.40 | 0.02 / 0.04 | 0.25 / 0.50 | 1.20 / 1.80 |
    ///
    /// 表の 12h write の列 (input の 2.5 倍) は持たない。この表を引く Codex backend
    /// の経路では 12 時間の寿命を頼めない (`prompt_cache_options` が 400 になる)
    /// ので、cache write の単価は 30m write の列。区分の集合を map ごと比べるのは、
    /// 12 時間の区分のような余計な区分が混ざっても気づくため。
    ///
    /// gpt-5.6-sol は $5 / $30 で、Standard 表に導入価格や期限の断りは無い。
    #[test]
    fn openai_rows_match_the_published_standard_table() {
        type Rates = [f64; 4];
        let rates = |[input, cached, write, output]: Rates| {
            BTreeMap::from([
                (TokenKind::input(), input),
                (TokenKind::input_cache_read(), cached),
                (TokenKind::input_cache_creation(), write),
                (TokenKind::output(), output),
            ])
        };
        let published: [(&str, Rates, Rates); 11] = [
            (
                "gpt-6.3-astra",
                [8.0, 0.4, 10.0, 40.0],
                [16.0, 0.8, 20.0, 60.0],
            ),
            (
                "gpt-6.2-astra",
                [8.0, 0.4, 10.0, 40.0],
                [16.0, 0.8, 20.0, 60.0],
            ),
            (
                "gpt-6-astra",
                [10.0, 1.0, 12.5, 50.0],
                [20.0, 2.0, 25.0, 75.0],
            ),
            ("gpt-6.2-sol", [2.0, 0.1, 2.5, 10.0], [4.0, 0.2, 5.0, 15.0]),
            ("gpt-6.1-sol", [2.0, 0.1, 2.5, 10.0], [4.0, 0.2, 5.0, 15.0]),
            ("gpt-6-sol", [2.0, 0.2, 2.5, 10.0], [4.0, 0.4, 5.0, 15.0]),
            (
                "gpt-6.1-terra",
                [1.0, 0.05, 1.25, 5.0],
                [2.0, 0.1, 2.5, 7.5],
            ),
            (
                "gpt-6-luna",
                [0.1, 0.01, 0.125, 0.5],
                [0.2, 0.02, 0.25, 0.75],
            ),
            (
                "gpt-5.6-sol",
                [5.0, 0.5, 6.25, 30.0],
                [10.0, 1.0, 12.5, 45.0],
            ),
            (
                "gpt-5.6-terra",
                [2.0, 0.2, 2.5, 12.0],
                [4.0, 0.4, 5.0, 18.0],
            ),
            (
                "gpt-5.6-luna",
                [0.2, 0.02, 0.25, 1.2],
                [0.4, 0.04, 0.5, 1.8],
            ),
        ];
        for (model, short, long) in published {
            let p = for_model(model).unwrap_or_else(|| panic!("{model} has a row"));
            assert_eq!(p.rates, rates(short), "{model} Short");
            let tier = p.long_context.as_ref().expect("priced by prompt length");
            assert_eq!(tier.prompt_over, 272_000, "{model}");
            assert_eq!(tier.rates, rates(long), "{model} Long");
        }
        assert_eq!(gaps(published.map(|(model, _, _)| model)), vec![]);
    }

    /// OpenAI の Long は、cache を含む `input_tokens` の総数が 272,000 を超えた
    /// 1 本に当たる。ちょうど 272,000 は Short。
    ///
    /// 料金表の規則: "use Short for requests with up to 272,000 input tokens,
    /// including cached input. Above 272,000 input tokens, Long rates apply to all
    /// input and output tokens in that request"。
    ///
    /// OpenAI の `input_tokens` は cached も cache write も含む総数なので、prompt の
    /// 長さは総数そのもの。Anthropic の行のように input + cache read + cache write
    /// と足すと、総数 272,000 (うち cached 200,000 / write 50,000) を 522,000 と
    /// 数えて Long にしてしまう。ここではその 1 本が Short に留まることを見る。
    ///
    /// gpt-6.1-terra、output 1,000:
    ///
    /// - 総数 272,000: 普通の入力 22,000 x 1 + cached 200,000 x 0.05 + write 50,000
    ///   x 1.25 + output 1,000 x 5 = $0.0995 (Short)
    /// - 総数 272,001: 普通の入力 22,001 x 2 + cached 200,000 x 0.1 + write 50,000
    ///   x 2.5 + output 1,000 x 7.5 = $0.196502 (Long。cache 分も output も上がる)
    #[test]
    fn openai_long_rates_apply_above_272k_input_tokens_cache_included() {
        let request = |total: u64| {
            let mut usage = TokenUsage::default();
            usage.set(TokenKind::input(), total);
            usage.set(TokenKind::input_cache_read(), 200_000);
            usage.set(TokenKind::input_cache_creation(), 50_000);
            usage.set(TokenKind::output(), 1_000);
            usage
        };
        let p = for_model("gpt-6.1-terra").unwrap();

        let at_the_threshold = request(272_000);
        assert_eq!(p.prompt_tokens(&at_the_threshold), 272_000);
        assert!(!p.is_long_context(&at_the_threshold));
        assert_eq!(cost_of_one("gpt-6.1-terra", &at_the_threshold), 0.0995);

        let over_it = request(272_001);
        assert_eq!(p.prompt_tokens(&over_it), 272_001);
        assert!(p.is_long_context(&over_it));
        assert_eq!(cost_of_one("gpt-6.1-terra", &over_it), 0.196502);

        // cache write の内訳が届かない記録 (cached だけ) でも、数えるのは総数。
        let mut cached_only = TokenUsage::default();
        cached_only.set(TokenKind::input(), 272_001);
        cached_only.set(TokenKind::input_cache_read(), 272_000);
        assert_eq!(p.prompt_tokens(&cached_only), 272_001);
        assert!(p.is_long_context(&cached_only));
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

    /// 1 本分の usage の額。その 1 本がしきい値を超えていれば全量を高い側で。
    ///
    /// 集計 (何本分かの和) では、どの 1 本が超えていたかを積むときに分けて
    /// おく。ここは 1 本だけなので、その場で判定して渡す。
    fn cost_of_one(model: &str, usage: &TokenUsage) -> f64 {
        let p = for_model(model).unwrap();
        let long = if p.is_long_context(usage) {
            usage.clone()
        } else {
            TokenUsage::default()
        };
        p.cost(usage, &long)
    }

    /// Haiku 5.5 は prompt の長さで単価が変わる。行が無いと gap になり、コストが出ない。
    ///
    /// 公式の pricing 表 (2026-12-22 確認、100 万トークンあたり USD):
    ///
    /// | prompt | input | 5m write | 1h write | cache read | output |
    /// |---|---|---|---|---|---|
    /// | 100,000 トークンまで | 0.10 | 0.125 | 0.20 | 0.01 | 0.50 |
    /// | 100,000 トークン超 | 0.50 | 0.625 | 1 | 0.05 | 2.50 |
    ///
    /// 行の `rates` が上の段、`long_context` が下の段としきい値を持つ。
    #[test]
    fn haiku_5_5_has_both_prices_from_the_official_table() {
        let p = for_model("claude-haiku-5-5").expect("Haiku 5.5 has a row");
        assert_eq!(
            p.rates,
            BTreeMap::from([
                (TokenKind::input(), 0.1),
                (TokenKind::input_cache_creation(), 0.125),
                (TokenKind::input_cache_creation_1h(), 0.2),
                (TokenKind::input_cache_read(), 0.01),
                (TokenKind::output(), 0.5),
            ])
        );
        let long = p.long_context.as_ref().expect("priced by prompt length");
        assert_eq!(long.prompt_over, 100_000);
        assert_eq!(
            long.rates,
            BTreeMap::from([
                (TokenKind::input(), 0.5),
                (TokenKind::input_cache_creation(), 0.625),
                (TokenKind::input_cache_creation_1h(), 1.0),
                (TokenKind::input_cache_read(), 0.05),
                (TokenKind::output(), 2.5),
            ])
        );
        assert_eq!(
            for_model("claude-haiku-5-5-20261221"),
            for_model("claude-haiku-5-5")
        );
        assert_eq!(gaps(["claude-haiku-5-5"]), vec![]);
        // 4.5 は prompt の長さで単価を変えない。
        assert_eq!(for_model("claude-haiku-4-5").unwrap().long_context, None);
    }

    /// prompt が 100,000 トークンちょうどの 1 本は安い側、100,001 なら高い側。
    ///
    /// prompt の長さは input + cache read + cache write の和 (「A request's prompt
    /// length counts all of its input tokens, including cache reads and cache
    /// writes」)。output は入らない。ここでは cache read の 1 トークンで境界を
    /// 越える — cache hit でも prompt の長さに入り、越えた 1 本は cache read も
    /// cache write も output も高い単価になる。
    ///
    /// 内訳は input 20,000 / cache read 50,000 (+1) / cache write 30,000 (うち
    /// 1 時間 10,000) / output 1,000。
    ///
    /// - 100,000: 0.002 + 0.0005 + 5 分 20,000 x 0.125 + 1h 10,000 x 0.2 + 0.0005
    ///   = $0.0075
    /// - 100,001: 0.01 + 50,001 x 0.05 + 5 分 20,000 x 0.625 + 1h 10,000 x 1
    ///   + 0.0025 = $0.03750005 (小数第 6 位で $0.0375)
    #[test]
    fn haiku_5_5_switches_above_100k_prompt_tokens() {
        let request = |cache_read: u64| {
            let mut usage = TokenUsage::default();
            usage.set(TokenKind::input(), 20_000);
            usage.set(TokenKind::input_cache_read(), cache_read);
            usage.set(TokenKind::input_cache_creation(), 30_000);
            usage.set(TokenKind::input_cache_creation_1h(), 10_000);
            usage.set(TokenKind::output(), 1_000);
            usage
        };
        let p = for_model("claude-haiku-5-5").unwrap();

        let at_the_threshold = request(50_000);
        assert_eq!(p.prompt_tokens(&at_the_threshold), 100_000);
        assert!(!p.is_long_context(&at_the_threshold));
        assert_eq!(cost_of_one("claude-haiku-5-5", &at_the_threshold), 0.0075);

        let over_it = request(50_001);
        assert_eq!(p.prompt_tokens(&over_it), 100_001);
        assert!(p.is_long_context(&over_it));
        assert_eq!(cost_of_one("claude-haiku-5-5", &over_it), 0.0375);
    }

    /// しきい値を超えた 1 本は、区分のどれもが高い側の単価で課金される。
    ///
    /// 区分を 1 つずつ 1,000,000 トークンにして、額がそのまま高い側の単価
    /// (USD / 100 万トークン) になることを見る。input の 1,000,000 で prompt は
    /// しきい値を超えるので、output だけの 1 本にはしきい値超えの input を添え、
    /// その分 ($0.50) を引く。区分ごとに見るのは、境界の 1 トークン差の額では
    /// 丸めに隠れて、どの区分が高い側で計算されたかを見分けられないため。
    #[test]
    fn haiku_5_5_charges_every_kind_at_the_higher_rate_above_the_threshold() {
        let one = |kind: TokenKind| {
            let mut usage = TokenUsage::default();
            usage.set(kind, 1_000_000);
            usage
        };
        assert_eq!(
            cost_of_one("claude-haiku-5-5", &one(TokenKind::input())),
            0.5
        );
        assert_eq!(
            cost_of_one("claude-haiku-5-5", &one(TokenKind::input_cache_read())),
            0.05
        );
        assert_eq!(
            cost_of_one("claude-haiku-5-5", &one(TokenKind::input_cache_creation())),
            0.625
        );
        let mut one_hour = one(TokenKind::input_cache_creation());
        one_hour.set(TokenKind::input_cache_creation_1h(), 1_000_000);
        assert_eq!(cost_of_one("claude-haiku-5-5", &one_hour), 1.0);
        let mut with_output = one(TokenKind::input());
        with_output.set(TokenKind::output(), 1_000_000);
        assert_eq!(cost_of_one("claude-haiku-5-5", &with_output), 0.5 + 2.5);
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
                "claude-haiku-5-5",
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
        assert_eq!(
            p.cost(
                &usage(TokenKind::input(), 1_000_000),
                &TokenUsage::default()
            ),
            5.0
        );
        assert_eq!(
            p.cost(
                &usage(TokenKind::output(), 1_000_000),
                &TokenUsage::default()
            ),
            25.0
        );
        assert_eq!(
            p.cost(
                &usage(TokenKind::input_cache_creation(), 1_000_000),
                &TokenUsage::default()
            ),
            6.25
        );
        assert_eq!(
            p.cost(
                &usage(TokenKind::input_cache_read(), 1_000_000),
                &TokenUsage::default()
            ),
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
        assert_eq!(p.cost(&all, &TokenUsage::default()), 36.75);
    }

    /// OpenAI 行ではキャッシュ分が `input` の内数。親から引いて 1 度だけ課金する。
    #[test]
    fn openai_cache_kinds_are_part_of_the_input_total() {
        let p = for_model("gpt-5.6-sol").unwrap();
        let mut observed = TokenUsage::default();
        observed.set(TokenKind::input(), 1_000_000);
        observed.set(TokenKind::input_cache_read(), 300_000);
        observed.set(TokenKind::input_cache_creation(), 200_000);

        // 普通の入力 50 万 x $5 + read 30 万 x $0.5 + write 20 万 x $6.25。
        assert_eq!(p.cost(&observed, &TokenUsage::default()), 2.5 + 0.15 + 1.25);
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

        assert_eq!(p.cost(&observed, &TokenUsage::default()), 3.5 + 0.15);
    }

    /// Anthropic 行の `input` はキャッシュ分を含まない。引かずに足す。
    #[test]
    fn anthropic_cache_kinds_stand_beside_the_input_total() {
        let p = for_model("claude-opus-5").unwrap();
        let mut observed = TokenUsage::default();
        observed.set(TokenKind::input(), 1_000_000);
        observed.set(TokenKind::input_cache_read(), 1_000_000);

        assert_eq!(p.cost(&observed, &TokenUsage::default()), 5.5);
    }

    /// 表に無い区分は課金に入らない。
    ///
    /// provider が固有の内訳を残しても、単価を書いていない限り合計は動かない。
    #[test]
    fn an_unlisted_kind_costs_nothing() {
        let p = for_model("claude-opus-5").unwrap();
        assert_eq!(
            p.cost(
                &usage(TokenKind::new("input.audio"), 1_000_000),
                &TokenUsage::default()
            ),
            0.0
        );
        assert_eq!(
            p.cost(
                &usage(TokenKind::output_reasoning(), 1_000_000),
                &TokenUsage::default()
            ),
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
                .cost(&TokenUsage::default(), &TokenUsage::default()),
            0.0
        );
    }

    /// 端数は小数第 6 位で切り揃える。浮動小数の末尾で試験が揺れないように。
    #[test]
    fn the_result_is_rounded() {
        let p = for_model("claude-haiku-4-5").unwrap();
        // 1 トークンは $0.000001。
        assert_eq!(
            p.cost(&usage(TokenKind::input(), 1), &TokenUsage::default()),
            0.000_001
        );
        // 丸めの下に落ちる分は 0 になる (cache read 1 トークン = $0.0000001)。
        assert_eq!(
            p.cost(
                &usage(TokenKind::input_cache_read(), 1),
                &TokenUsage::default()
            ),
            0.0
        );
    }
}
