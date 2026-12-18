//! Responses SSE から Anthropic Messages SSE への変換。

use std::collections::VecDeque;

use bytes::Bytes;
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use crate::egress::BodyStream;
use crate::{Error, Result};

pub(crate) const MAX_EVENT: usize = 256 * 1024;

pub fn translate(body: BodyStream) -> BodyStream {
    let state = State {
        body,
        translator: Translator::default(),
        pending: VecDeque::new(),
        finished: false,
    };
    Box::pin(futures_util::stream::unfold(
        state,
        |mut state| async move {
            loop {
                if let Some(chunk) = state.pending.pop_front() {
                    return Some((Ok(chunk), state));
                }
                if state.finished {
                    return None;
                }
                match state.body.next().await {
                    Some(Ok(chunk)) => match state.translator.push(&chunk) {
                        Ok(chunks) => state.pending.extend(chunks),
                        Err(error) => {
                            state.finished = true;
                            return Some((Err(error), state));
                        }
                    },
                    Some(Err(error)) => {
                        state.finished = true;
                        return Some((Err(error), state));
                    }
                    None => {
                        state.finished = true;
                        match state.translator.finish() {
                            Ok(chunks) => state.pending.extend(chunks),
                            Err(error) => return Some((Err(error), state)),
                        }
                    }
                }
            }
        },
    ))
}

struct State {
    body: BodyStream,
    translator: Translator,
    pending: VecDeque<Bytes>,
    finished: bool,
}

#[derive(Default)]
struct Translator {
    held: Vec<u8>,
    event: Vec<u8>,
    started: bool,
    block: Option<Block>,
    next_index: u64,
    model: String,
    saw_tool: bool,
    failed: bool,
}

enum Block {
    Text(u64),
    Tool(ToolBlock),
}

/// 開いている tool_use block と、その引数の出し方を決める状態。
///
/// 上流は引数を delta (断片) と確定値 (`function_call_arguments.done` の
/// `arguments`、item の `arguments`) の両方で運びうる。delta を 1 本でも出した
/// block は delta だけを使い、出していない block は閉じる直前に確定値を
/// 1 本の delta で出す ([`Translator::close_block`])。
struct ToolBlock {
    index: u64,
    /// 非空の `input_json_delta` を出したか。
    streamed: bool,
    /// 上流が載せた引数の全体のうち、最後に届いたもの (空文字は持たない)。
    arguments: Option<String>,
}

impl ToolBlock {
    /// 引数の全体を覚える。後から届いた値が item のより新しい状態なので上書きする。
    fn remember(&mut self, arguments: Option<&str>) {
        if let Some(arguments) = arguments.filter(|arguments| !arguments.is_empty()) {
            self.arguments = Some(arguments.to_owned());
        }
    }
}

impl Translator {
    fn push(&mut self, chunk: &[u8]) -> Result<Vec<Bytes>> {
        let mut output = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.held);
                output.extend(self.line(&line)?);
            } else {
                if self.held.len() + self.event.len() >= MAX_EVENT {
                    return Err(Error::upstream_response(
                        "Responses API",
                        "Responses SSE event is too large".to_owned(),
                    ));
                }
                self.held.push(byte);
            }
        }
        Ok(output)
    }

    fn finish(&mut self) -> Result<Vec<Bytes>> {
        let mut output = Vec::new();
        let line = std::mem::take(&mut self.held);
        if !line.is_empty() {
            output.extend(self.line(&line)?);
        }
        output.extend(self.finish_event()?);
        Ok(output)
    }

    fn line(&mut self, line: &[u8]) -> Result<Vec<Bytes>> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return self.finish_event();
        }
        let Some(data) = line.strip_prefix(b"data:") else {
            return Ok(Vec::new());
        };
        let data = data.strip_prefix(b" ").unwrap_or(data);
        if !self.event.is_empty() {
            self.event.push(b'\n');
        }
        self.event.extend_from_slice(data);
        Ok(Vec::new())
    }

    fn finish_event(&mut self) -> Result<Vec<Bytes>> {
        let raw = std::mem::take(&mut self.event);
        if raw.is_empty() || raw == b"[DONE]" {
            return Ok(Vec::new());
        }
        let event: Value = serde_json::from_slice(&raw)?;
        self.convert(&event)
    }

    fn convert(&mut self, event: &Value) -> Result<Vec<Bytes>> {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(model) = event
            .pointer("/response/model")
            .or_else(|| event.get("model"))
            .and_then(Value::as_str)
        {
            self.model = model.to_owned();
        }
        let mut output = Vec::new();
        match kind {
            "response.output_item.added" => {
                let item = &event["item"];
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        self.ensure_started(&mut output);
                        self.close_block(&mut output);
                        let index = self.take_index();
                        let mut tool = ToolBlock {
                            index,
                            streamed: false,
                            arguments: None,
                        };
                        tool.remember(item.get("arguments").and_then(Value::as_str));
                        self.block = Some(Block::Tool(tool));
                        self.saw_tool = true;
                        output.push(sse(
                            "content_block_start",
                            json!({
                                "type":"content_block_start",
                                "index":index,
                                "content_block":{
                                    "type":"tool_use",
                                    "id":item.get("call_id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or("call"),
                                    "name":item.get("name").and_then(Value::as_str).unwrap_or("tool"),
                                    "input":{}
                                }
                            }),
                        ));
                    }
                    Some("message") => self.ensure_started(&mut output),
                    Some("reasoning") => {}
                    _ => {}
                }
            }
            "response.output_text.delta" | "response.content_part.delta" => {
                self.ensure_started(&mut output);
                let delta = event
                    .get("delta")
                    .and_then(Value::as_str)
                    .or_else(|| event.pointer("/part/text").and_then(Value::as_str))
                    .unwrap_or("");
                let index = match self.block {
                    Some(Block::Text(index)) => index,
                    _ => {
                        self.close_block(&mut output);
                        let index = self.take_index();
                        self.block = Some(Block::Text(index));
                        output.push(sse(
                            "content_block_start",
                            json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
                        ));
                        index
                    }
                };
                output.push(sse(
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":delta}}),
                ));
            }
            "response.function_call_arguments.delta" => {
                self.ensure_started(&mut output);
                let tool = self.open_tool()?;
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or("");
                if !delta.is_empty() {
                    tool.streamed = true;
                }
                output.push(input_json_delta(tool.index, delta));
            }
            "response.function_call_arguments.done" => {
                self.ensure_started(&mut output);
                self.open_tool()?
                    .remember(event.get("arguments").and_then(Value::as_str));
            }
            "response.output_item.done" => {
                let item = &event["item"];
                if item.get("type").and_then(Value::as_str) == Some("function_call")
                    && let Some(Block::Tool(tool)) = &mut self.block
                {
                    tool.remember(item.get("arguments").and_then(Value::as_str));
                }
                self.close_block(&mut output);
            }
            "response.completed" => {
                self.ensure_started(&mut output);
                self.close_block(&mut output);
                let response = &event["response"];
                let status = response.get("status").and_then(Value::as_str);
                let incomplete = response
                    .pointer("/incomplete_details/reason")
                    .and_then(Value::as_str);
                let stop_reason = if status == Some("incomplete")
                    || matches!(incomplete, Some("max_tokens" | "max_output_tokens"))
                {
                    "max_tokens"
                } else if self.saw_tool {
                    "tool_use"
                } else {
                    "end_turn"
                };
                output.push(sse(
                    "message_delta",
                    json!({
                        "type":"message_delta",
                        "delta":{"stop_reason":stop_reason,"stop_sequence":null},
                        "usage":usage(response.get("usage"))
                    }),
                ));
                output.push(sse("message_stop", json!({"type":"message_stop"})));
            }
            "error" | "response.failed" if !self.failed => {
                self.failed = true;
                let error = event
                    .get("error")
                    .or_else(|| event.pointer("/response/error"))
                    .unwrap_or(event);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI response failed");
                output.push(sse(
                    "error",
                    json!({
                        "type":"error",
                        "error":{
                            "type":error_type(message),
                            "message":message
                        }
                    }),
                ));
            }
            _ => {}
        }
        Ok(output)
    }

    fn ensure_started(&mut self, output: &mut Vec<Bytes>) {
        if self.started {
            return;
        }
        self.started = true;
        output.push(sse(
            "message_start",
            json!({
                "type":"message_start",
                "message":{
                    "id":"msg_openai",
                    "type":"message",
                    "role":"assistant",
                    "model":self.model,
                    "content":[],
                    "stop_reason":null,
                    "stop_sequence":null,
                    "usage":{"input_tokens":0,"output_tokens":0}
                }
            }),
        ));
    }

    /// 引数のイベントが指す、開いている tool_use block。
    fn open_tool(&mut self) -> Result<&mut ToolBlock> {
        match &mut self.block {
            Some(Block::Tool(tool)) => Ok(tool),
            _ => Err(Error::upstream_response(
                "Responses API",
                "tool arguments arrived before the tool item".to_owned(),
            )),
        }
    }

    /// 開いている block を閉じる。
    ///
    /// tool_use block で delta を出していなければ、閉じる前に確定値を 1 本の
    /// `input_json_delta` で出す。クライアントは stop の時点までの delta から
    /// 入力を作る (start の `input` は `{}` で、版によっては読まない) ので、
    /// stop より後では間に合わない。どのイベントで閉じても (item の done、
    /// 次の item、`response.completed`) ここを通る。
    fn close_block(&mut self, output: &mut Vec<Bytes>) {
        if let Some(block) = self.block.take() {
            let index = match block {
                Block::Text(index) => index,
                Block::Tool(tool) => {
                    if !tool.streamed
                        && let Some(arguments) = &tool.arguments
                    {
                        output.push(input_json_delta(tool.index, arguments));
                    }
                    tool.index
                }
            };
            output.push(sse(
                "content_block_stop",
                json!({"type":"content_block_stop","index":index}),
            ));
        }
    }

    fn take_index(&mut self) -> u64 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }
}

fn error_type(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.contains("overload") || message.contains("try again later") {
        "overloaded_error"
    } else if message.contains("invalid request") || message.contains("invalid_request") {
        "invalid_request_error"
    } else {
        "api_error"
    }
}

/// Responses の usage を Messages の usage へ写す。
///
/// `input_tokens` の意味が方言で違う。OpenAI はキャッシュ分を含む総数、Anthropic
/// は**キャッシュ以外**の入力で、キャッシュ分は別欄に並ぶ。受け取る側は
/// Anthropic の意味で足し合わせるので、内訳を引いてから渡す。
fn usage(value: Option<&Value>) -> Value {
    let value = value.unwrap_or(&Value::Null);
    let field = |pointer: &str| value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = field("/input_tokens_details/cached_tokens");
    let cache_write = field("/input_tokens_details/cache_write_tokens");
    json!({
        "input_tokens": field("/input_tokens").saturating_sub(cache_read).saturating_sub(cache_write),
        "output_tokens": field("/output_tokens"),
        "cache_creation_input_tokens": cache_write,
        "cache_read_input_tokens": cache_read,
        "reasoning_output_tokens": field("/output_tokens_details/reasoning_tokens")
    })
}

fn input_json_delta(index: u64, partial_json: &str) -> Bytes {
    sse(
        "content_block_delta",
        json!({
            "type":"content_block_delta",
            "index":index,
            "delta":{"type":"input_json_delta","partial_json":partial_json}
        }),
    )
}

fn sse(event: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    async fn translated(chunks: Vec<&'static [u8]>) -> String {
        let body: BodyStream = Box::pin(stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok(Bytes::from_static(chunk))),
        ));
        let bytes = crate::egress::collect_body(translate(body)).await.unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// text と tool call を Anthropic の block lifecycle に変換する。
    #[tokio::test]
    async fn converts_text_tool_and_usage_events() {
        let output = translated(vec![
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            b"data: {\"type\":\"response.output_item.done\"}\n\n",
            b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\"}}\n\n",
            b"data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"path\\\":\\\"a\\\"}\"}\n\n",
            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":3},\"output_tokens_details\":{\"reasoning_tokens\":2}}}}\n\n",
        ]).await;

        assert!(output.contains("message_start"), "{output}");
        assert!(output.contains("text_delta"), "{output}");
        assert!(output.contains("tool_use"), "{output}");
        assert!(output.contains("input_json_delta"), "{output}");
        assert!(output.contains("\"stop_reason\":\"tool_use\""), "{output}");
        assert!(output.contains("\"cache_read_input_tokens\":3"), "{output}");
        assert!(output.contains("\"reasoning_output_tokens\":2"), "{output}");
    }

    /// `input_tokens` は Anthropic の意味 — キャッシュ分を含まない入力で返す。
    ///
    /// OpenAI の総数 (10) から cached (3) と cache write (2) を引いた 5。
    #[tokio::test]
    async fn reports_input_tokens_without_the_cached_share() {
        let output = translated(vec![
            b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":3,\"cache_write_tokens\":2}}}}\n\n",
        ]).await;

        assert!(output.contains("\"input_tokens\":5"), "{output}");
        assert!(output.contains("\"cache_read_input_tokens\":3"), "{output}");
        assert!(
            output.contains("\"cache_creation_input_tokens\":2"),
            "{output}"
        );
    }

    /// 同じ upstream failure を表す error と response.failed は、クライアントへ 1 件だけ返す。
    #[tokio::test]
    async fn emits_one_error_for_a_single_failure() {
        let output = translated(vec![
            b"data: {\"type\":\"error\",\"error\":{\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n",
            b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"OpenAI response failed\"}}}\n\n",
        ])
        .await;

        assert_eq!(output.matches("event: error").count(), 1, "{output}");
        assert!(output.contains("\"type\":\"overloaded_error\""), "{output}");
    }

    // ---- tool call の引数: delta と確定値 ----
    //
    // Responses API は 1 つの function_call の引数を 3 か所に載せる。
    //
    // | イベント | 欄 | 中身 |
    // |---|---|---|
    // | `response.function_call_arguments.delta` | `delta` | 引数の JSON 文字列の断片 (0 本以上) |
    // | `response.function_call_arguments.done` | `arguments` | 確定した引数の全体 |
    // | `response.output_item.done` (function_call) | `item.arguments` | 同上 (item の最終状態) |
    //
    // 現行の Codex backend は 3 つとも出し、delta の連結と 2 つの確定値は一致する
    // (2026-12-18 の実測、docs/findings/2026-12-18-openai-tool-arguments-delta-and-done.md)。
    // ただし上流が delta を出さずに確定値だけを返すと、delta だけから引数を作る
    // 変換ではクライアントに start (`input: {}`) と stop しか届かない。Claude Code は
    // それを入力 `{}` として tool を実行し、必須引数の欠けで失敗する (gateway は
    // エラーにしないので気づきにくい)。そこで:
    //
    // - 非空の delta を 1 本でも出した block は delta だけを使う (確定値で二重に出さない)
    // - 出していない block は、閉じる直前に確定値 (後から届いた方) を
    //   `input_json_delta` 1 本で出す
    //
    // 空文字の delta は「出した」に数えない。空の `partial_json` だけでは
    // 入力が作れない (非ストリームの集約は空文字を JSON として読めず失敗する)。

    /// upstream の Responses イベント列を SSE にして通し、出てきた Messages の
    /// イベント (data の JSON) を順に返す。
    async fn translated_events(events: &[Value]) -> Vec<Value> {
        let output = translated_owned(events).await;
        output
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }

    async fn translated_owned(events: &[Value]) -> String {
        let bytes = crate::egress::collect_body(translate(upstream_body(events)))
            .await
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    fn upstream_body(events: &[Value]) -> BodyStream {
        let chunks: Vec<Result<Bytes>> = events
            .iter()
            .map(|event| Ok(Bytes::from(format!("data: {event}\n\n"))))
            .collect();
        Box::pin(stream::iter(chunks))
    }

    /// `index` の tool_use block に起きたことを順に並べる
    /// (`start` / `delta:<partial_json>` / `stop`)。
    fn tool_lifecycle(events: &[Value], index: u64) -> Vec<String> {
        events
            .iter()
            .filter(|event| event["index"] == index)
            .map(|event| match event["type"].as_str().unwrap() {
                "content_block_start" => {
                    assert_eq!(event["content_block"]["type"], "tool_use", "{event}");
                    assert_eq!(event["content_block"]["input"], json!({}), "{event}");
                    "start".to_owned()
                }
                "content_block_delta" => {
                    assert_eq!(event["delta"]["type"], "input_json_delta", "{event}");
                    format!("delta:{}", event["delta"]["partial_json"].as_str().unwrap())
                }
                "content_block_stop" => "stop".to_owned(),
                other => panic!("unexpected event {other}: {event}"),
            })
            .collect()
    }

    const ARGS: &str = r#"{"command":"echo lab-ok"}"#;

    /// 実測の Codex backend と同じ形の function_call の added (`arguments` は空)。
    fn added(id: &str) -> Value {
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":id,"call_id":format!("call_{id}"),"name":"Bash","arguments":"","status":"in_progress"}})
    }

    fn arguments_delta(id: &str, delta: &str) -> Value {
        json!({"type":"response.function_call_arguments.delta","item_id":id,"output_index":0,"delta":delta})
    }

    fn arguments_done(id: &str, arguments: &str) -> Value {
        json!({"type":"response.function_call_arguments.done","item_id":id,"output_index":0,"arguments":arguments})
    }

    fn item_done(id: &str, arguments: Option<&str>) -> Value {
        let mut item = json!({"type":"function_call","id":id,"call_id":format!("call_{id}"),"name":"Bash","status":"completed"});
        if let Some(arguments) = arguments {
            item["arguments"] = json!(arguments);
        }
        json!({"type":"response.output_item.done","output_index":0,"item":item})
    }

    fn completed() -> Value {
        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}})
    }

    /// 形 1: delta なし + `function_call_arguments.done` だけ。
    ///
    /// item.done の item には arguments を載せず、`arguments.done` だけが引数を
    /// 運ぶ。その値を delta 1 本で出し、それから block を閉じる (stop の後に出すと
    /// クライアントは block を閉じた時点の `{}` で tool を実行する)。
    #[tokio::test]
    async fn sends_the_arguments_done_value_when_no_delta_came() {
        let events = translated_events(&[
            added("fc_1"),
            arguments_done("fc_1", ARGS),
            item_done("fc_1", None),
            completed(),
        ])
        .await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", &format!("delta:{ARGS}"), "stop"]
        );
    }

    /// 形 2: delta なし + `output_item.done` の `item.arguments` だけ。
    ///
    /// `function_call_arguments.done` も来ない上流でも、item の最終状態から
    /// 引数を出す。
    #[tokio::test]
    async fn sends_the_done_items_arguments_when_no_delta_came() {
        let events =
            translated_events(&[added("fc_1"), item_done("fc_1", Some(ARGS)), completed()]).await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", &format!("delta:{ARGS}"), "stop"]
        );
    }

    /// 形 3: delta あり + 確定値あり (現行の Codex backend の形)。
    ///
    /// delta をそのまま 1 本ずつ写し、確定値は出さない。確定値も出すと
    /// クライアントは delta の連結の後ろに同じ JSON をもう一度つなげ、
    /// 入力が JSON として壊れる。
    #[tokio::test]
    async fn does_not_repeat_the_arguments_after_deltas() {
        let events = translated_events(&[
            added("fc_1"),
            arguments_delta("fc_1", r#"{"command":"#),
            arguments_delta("fc_1", r#""echo lab-ok"}"#),
            arguments_done("fc_1", ARGS),
            item_done("fc_1", Some(ARGS)),
            completed(),
        ])
        .await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            [
                "start",
                r#"delta:{"command":"#,
                r#"delta:"echo lab-ok"}"#,
                "stop"
            ]
        );
    }

    /// 空文字の delta だけでは「出した」に数えず、確定値を出す。
    ///
    /// 空の `partial_json` は入力に何も足さない。これを「出した」に数えると
    /// 形 1 と同じく入力が `{}` のまま残る。空の delta 自体はそのまま写す
    /// (届いたイベントは落とさない)。
    #[tokio::test]
    async fn an_empty_delta_does_not_count_as_streamed_arguments() {
        let events = translated_events(&[
            added("fc_1"),
            arguments_delta("fc_1", ""),
            arguments_done("fc_1", ARGS),
            item_done("fc_1", Some(ARGS)),
            completed(),
        ])
        .await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", "delta:", &format!("delta:{ARGS}"), "stop"]
        );
    }

    /// 引数の無い tool で確定値も空なら、delta を足さない (入力は start の `{}`)。
    ///
    /// 空文字を `input_json_delta` にしても入力は作れず、非ストリームの集約では
    /// JSON として読めずに失敗する。
    #[tokio::test]
    async fn sends_no_delta_for_empty_arguments() {
        let events = translated_events(&[
            added("fc_1"),
            arguments_done("fc_1", ""),
            item_done("fc_1", Some("")),
            completed(),
        ])
        .await;

        assert_eq!(tool_lifecycle(&events, 0), ["start", "stop"]);
    }

    /// `output_item.done` が来ないまま `response.completed` で閉じる block も、
    /// 閉じる前に確定値を出す (どの経路で閉じても同じ)。
    #[tokio::test]
    async fn sends_the_arguments_when_the_response_completes_the_block() {
        let events =
            translated_events(&[added("fc_1"), arguments_done("fc_1", ARGS), completed()]).await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", &format!("delta:{ARGS}"), "stop"]
        );
    }

    /// added の item に引数が載っていて、その後に何も来なければそれを使う。
    ///
    /// 実測の Codex backend の added は `arguments: ""` だが、added の item も
    /// その時点の item の状態なので、後から何も来なければ最後に知った値として使う。
    #[tokio::test]
    async fn sends_the_added_items_arguments_when_nothing_else_came() {
        let mut first = added("fc_1");
        first["item"]["arguments"] = json!(ARGS);
        let events = translated_events(&[first, item_done("fc_1", None), completed()]).await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", &format!("delta:{ARGS}"), "stop"]
        );
    }

    /// 1 応答に function_call が 2 つあると、上流は item を 1 つずつ順に流す
    /// (added → 引数 → done → 次の added。実測)。delta を出したかどうかと確定値は
    /// block ごとに持ち、前の block の状態を次へ持ち越さない。
    ///
    /// 1 つ目は delta あり、2 つ目は delta なし + 確定値だけ。2 つ目にも引数が
    /// 1 回だけ載り、1 つ目に確定値が重ならない。
    #[tokio::test]
    async fn keeps_arguments_per_tool_block() {
        let read = r#"{"path":"a.txt"}"#;
        let events = translated_events(&[
            added("fc_1"),
            arguments_delta("fc_1", ARGS),
            arguments_done("fc_1", ARGS),
            item_done("fc_1", Some(ARGS)),
            added("fc_2"),
            arguments_done("fc_2", read),
            item_done("fc_2", Some(read)),
            completed(),
        ])
        .await;

        assert_eq!(
            tool_lifecycle(&events, 0),
            ["start", &format!("delta:{ARGS}"), "stop"]
        );
        assert_eq!(
            tool_lifecycle(&events, 1),
            ["start", &format!("delta:{read}"), "stop"]
        );
    }

    /// tool の item より前に届いた `arguments.done` は、delta と同じく upstream の
    /// 応答の誤りとして止める (どの block の引数か決められない)。
    #[tokio::test]
    async fn arguments_done_before_the_tool_item_is_an_error() {
        let result = crate::egress::collect_body(translate(upstream_body(&[
            arguments_done("fc_1", ARGS),
            completed(),
        ])))
        .await;

        assert!(result.is_err());
    }

    /// クライアントが `stream: false` の時 (非ストリームの集約) も、3 つの形で
    /// tool_use の `input` が同じ引数になる。
    ///
    /// 非ストリームの応答は、この変換の出力 (Messages SSE) を egress が 1 つの
    /// JSON に集め直したもの。集約は `input_json_delta` の連結だけから `input` を
    /// 作るので、変換が確定値を delta にして出せば集約にもそのまま載る。
    #[tokio::test]
    async fn collected_message_has_the_arguments_in_every_shape() {
        use crate::egress::{Headers, Response, ResponseMode, SentResponse, finish_response};

        let shapes = [
            (
                "delta なし + arguments.done だけ",
                vec![
                    added("fc_1"),
                    arguments_done("fc_1", ARGS),
                    item_done("fc_1", None),
                    completed(),
                ],
            ),
            (
                "delta なし + item.done だけ",
                vec![added("fc_1"), item_done("fc_1", Some(ARGS)), completed()],
            ),
            (
                "delta あり + 確定値あり",
                vec![
                    added("fc_1"),
                    arguments_delta("fc_1", r#"{"command":"#),
                    arguments_delta("fc_1", r#""echo lab-ok"}"#),
                    arguments_done("fc_1", ARGS),
                    item_done("fc_1", Some(ARGS)),
                    completed(),
                ],
            ),
        ];
        for (shape, events) in shapes {
            let mut headers = Headers::default();
            headers.set("content-type", "text/event-stream");
            let response = finish_response(SentResponse {
                response: Response {
                    status: 200,
                    headers,
                    body: translate(upstream_body(&events)),
                },
                mode: ResponseMode::CollectMessagesSse,
                dropped: Vec::new(),
            })
            .await
            .unwrap();
            let body: Value =
                serde_json::from_slice(&crate::egress::collect_body(response.body).await.unwrap())
                    .unwrap();

            assert_eq!(body["stop_reason"], "tool_use", "{shape}: {body}");
            assert_eq!(
                body["content"],
                json!([{"type":"tool_use","id":"call_fc_1","name":"Bash","input":{"command":"echo lab-ok"}}]),
                "{shape}: {body}"
            );
        }
    }

    /// chunk が SSE 行の途中で切れてもイベントを失わない。
    #[tokio::test]
    async fn survives_chunk_boundaries() {
        let output = translated(vec![
            b"data: {\"type\":\"response.output_text.",
            b"delta\",\"delta\":\"ok\"}\n\n",
            b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
        ])
        .await;
        assert!(output.contains("\"text\":\"ok\""), "{output}");
        assert!(output.contains("message_stop"), "{output}");
    }
}
