use anyhow::{Context, Result, bail};
use futures::StreamExt;

use super::types::{
    ApiError, ChatChunk, ChatCompletion, ChatRequest, FunctionCall, Message, ToolCall,
    ToolCallDelta, ToolDef,
};

/// Client for an OpenAI-compatible chat completions API. The model is
/// passed per call: automaton configures models separately per role
/// (DESIGN.md section 6).
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl Client {
    pub fn new(base_url: String, api_key: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            // Connect phase only: a total `timeout()` would cut long-running
            // streams off mid-generation.
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .context("failed to build the HTTP client")?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
        })
    }

    /// Sends a non-streaming chat completion request (used by subagents).
    pub async fn chat(&self, model: &str, messages: &[Message]) -> Result<Message> {
        let request = build_request(model, messages, None, false);
        self.complete(request).await
    }

    /// Non-streaming chat completion with tools (the analyst subagent loop).
    pub async fn chat_with_tools(
        &self,
        model: &str,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> Result<Message> {
        let request = build_request(model, messages, Some(tools), false);
        self.complete(request).await
    }

    async fn complete(&self, request: ChatRequest) -> Result<Message> {
        let response = self.send(&request).await?;
        let completion: ChatCompletion = response
            .json()
            .await
            .context("failed to parse the API response")?;
        let choice = completion
            .choices
            .into_iter()
            .next()
            .context("the API returned no choices")?;
        Ok(Message::Assistant {
            content: choice.message.content,
            tool_calls: choice.message.tool_calls,
        })
    }

    /// Sends a streaming chat completion request, feeding assistant text
    /// deltas to `on_text` as they arrive. Returns the assembled assistant
    /// message (content + tool calls).
    pub async fn stream_chat(
        &self,
        model: &str,
        messages: &[Message],
        tools: Option<&[ToolDef]>,
        mut on_text: impl FnMut(&str),
    ) -> Result<Message> {
        let request = build_request(model, messages, tools, true);
        let response = self.send(&request).await?;

        let mut accumulator = Accumulator::new();
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();

        'outer: while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("failed to read the response stream")?;
            buffer.extend_from_slice(&chunk);
            while let Some(len) = frame_len(&buffer) {
                let frame: Vec<u8> = buffer.drain(..len).collect();
                match sse_data(&frame).as_deref() {
                    Some("[DONE]") => break 'outer,
                    Some(data) => {
                        let chunk: ChatChunk = serde_json::from_str(data)
                            .with_context(|| format!("malformed stream chunk: {data}"))?;
                        for choice in chunk.choices {
                            if let Some(text) = choice.delta.content {
                                accumulator.push_text(&text);
                                on_text(&text);
                            }
                            accumulator.push_tool_deltas(
                                choice.delta.tool_calls.unwrap_or_default(),
                            );
                        }
                    }
                    None => {}
                }
            }
        }

        Ok(accumulator.into_message())
    }

    async fn send(&self, request: &ChatRequest) -> Result<reqwest::Response> {
        let url = format!("{}/chat/completions", self.base_url);
        let mut builder = self.http.post(&url).json(request);
        // The API key is optional (local LLM servers may require no key):
        // an empty key sends NO Authorization header at all — not even an
        // empty `Bearer `.
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }
        let response = builder
            .send()
            .await
            .with_context(|| format!("failed to reach {url}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<ApiError>(&body)
                .map(|error| error.error.message)
                .unwrap_or_else(|_| body);
            bail!("API error {status}: {message}");
        }

        Ok(response)
    }
}

fn build_request(
    model: &str,
    messages: &[Message],
    tools: Option<&[ToolDef]>,
    stream: bool,
) -> ChatRequest {
    ChatRequest {
        model: model.to_string(),
        messages: messages.to_vec(),
        tools: tools.map(<[ToolDef]>::to_vec),
        stream,
    }
}

/// Number of leading bytes forming one complete SSE frame (terminated by a
/// blank line — `\n\n` or `\r\n\r\n`), or `None` if the buffer holds no
/// complete frame yet.
fn frame_len(buffer: &[u8]) -> Option<usize> {
    let lf = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|position| position + 2);
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| position + 4);
    match (lf, crlf) {
        (Some(lf), Some(crlf)) => Some(lf.min(crlf)),
        (Some(lf), None) => Some(lf),
        (None, Some(crlf)) => Some(crlf),
        (None, None) => None,
    }
}

/// Extracts the payload of an SSE frame: all `data:` lines joined with
/// "\n". Returns `None` for frames without a data field (comments, other
/// fields) or invalid UTF-8.
fn sse_data(frame: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut data = Vec::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if data.is_empty() {
        None
    } else {
        Some(data.join("\n"))
    }
}

/// Assembles an assistant message from streaming deltas.
#[derive(Default)]
pub struct Accumulator {
    content: String,
    tool_calls: Vec<Option<PendingToolCall>>,
}

#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl Accumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_text(&mut self, text: &str) {
        self.content.push_str(text);
    }

    pub fn push_tool_deltas(&mut self, deltas: impl IntoIterator<Item = ToolCallDelta>) {
        for delta in deltas {
            while self.tool_calls.len() <= delta.index {
                self.tool_calls.push(None);
            }
            let slot = self.tool_calls[delta.index]
                .get_or_insert_with(PendingToolCall::default);
            if let Some(id) = delta.id {
                slot.id = Some(id);
            }
            if let Some(function) = delta.function {
                if let Some(name) = function.name {
                    slot.name.push_str(&name);
                }
                if let Some(arguments) = function.arguments {
                    slot.arguments.push_str(&arguments);
                }
            }
        }
    }

    pub fn into_message(self) -> Message {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_iter()
            .flatten()
            .filter_map(|pending| {
                let id = pending.id?;
                Some(ToolCall {
                    id,
                    kind: "function".to_string(),
                    function: FunctionCall {
                        name: pending.name,
                        arguments: pending.arguments,
                    },
                })
            })
            .collect();
        Message::Assistant {
            content: if self.content.is_empty() {
                None
            } else {
                Some(self.content)
            },
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mock HTTP server that captures the request headers of one request
    /// and then closes the connection; returns the captured headers.
    async fn capture_request_headers(api_key: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.windows(4).any(|windowed| windowed == b"\r\n\r\n") {
                if stream.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                buf.push(byte[0]);
            }
            let headers = String::from_utf8_lossy(&buf).to_lowercase();
            stream.shutdown().await.ok();
            headers
        });

        let client = Client::new(format!("http://{addr}/v1"), api_key.to_string()).unwrap();
        // The mock never answers a valid completion — the client's error is
        // irrelevant; only the captured headers matter.
        let _ = client
            .chat("test-model", &[Message::User { content: "hi".to_string() }])
            .await;
        server.await.unwrap()
    }

    #[tokio::test]
    async fn a_set_key_sends_the_bearer_header() {
        let headers = capture_request_headers("secret-key").await;
        assert!(
            headers.contains("authorization: bearer secret-key"),
            "unexpected headers: {headers}"
        );
    }

    #[tokio::test]
    async fn an_empty_key_sends_no_authorization_header() {
        let headers = capture_request_headers("").await;
        assert!(
            !headers.contains("authorization"),
            "an empty key must omit the header entirely, got: {headers}"
        );
    }

    #[test]
    fn frames_are_split_on_blank_lines() {
        let buffer = b"data: first\n\ndata: second\n\n";
        let first_len = frame_len(buffer).unwrap();
        assert_eq!(&buffer[..first_len], b"data: first\n\n");
        assert_eq!(sse_data(&buffer[..first_len]).as_deref(), Some("first"));

        let rest = &buffer[first_len..];
        let second_len = frame_len(rest).unwrap();
        assert_eq!(sse_data(&rest[..second_len]).as_deref(), Some("second"));
        assert_eq!(frame_len(&rest[second_len..]), None);
    }

    #[test]
    fn incomplete_frame_is_not_returned() {
        assert_eq!(frame_len(b"data: partial\n"), None);
        assert_eq!(frame_len(b"data: partial\n\nmore"), Some(15));
    }

    #[test]
    fn done_sentinel_is_recognized() {
        assert_eq!(sse_data(b"data: [DONE]\n\n").as_deref(), Some("[DONE]"));
    }

    #[test]
    fn comment_frames_are_ignored() {
        assert_eq!(sse_data(b": keep-alive\n\n"), None);
    }

    #[test]
    fn crlf_lines_are_tolerated() {
        assert_eq!(sse_data(b"data: hello\r\n\r\n").as_deref(), Some("hello"));
    }

    #[test]
    fn crlf_frame_separators_are_split() {
        let buffer = b"data: first\r\n\r\ndata: second\r\n\r\n";
        let first_len = frame_len(buffer).unwrap();
        assert_eq!(&buffer[..first_len], b"data: first\r\n\r\n");
        assert_eq!(sse_data(&buffer[..first_len]).as_deref(), Some("first"));

        let rest = &buffer[first_len..];
        let second_len = frame_len(rest).unwrap();
        assert_eq!(sse_data(&rest[..second_len]).as_deref(), Some("second"));
        assert_eq!(frame_len(&rest[second_len..]), None);
    }

    #[test]
    fn accumulator_assembles_text_and_tool_calls() {
        let mut accumulator = Accumulator::new();
        let chunks: Vec<ChatChunk> = serde_json::from_str(
            r#"[
                {"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]},
                {"choices":[{"delta":{"content":" world"},"finish_reason":null}]},
                {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"pat"}}]},"finish_reason":null}]},
                {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"h\": \"src/main.rs\"}"}}]},"finish_reason":"tool_calls"}]}
            ]"#,
        )
        .unwrap();
        for chunk in chunks {
            for choice in chunk.choices {
                if let Some(text) = choice.delta.content {
                    accumulator.push_text(&text);
                }
                accumulator.push_tool_deltas(choice.delta.tool_calls.unwrap_or_default());
            }
        }

        match accumulator.into_message() {
            Message::Assistant {
                content,
                tool_calls,
            } => {
                assert_eq!(content.as_deref(), Some("Hello world"));
                let calls = tool_calls.expect("tool calls expected");
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, "call_1");
                assert_eq!(calls[0].function.name, "read_file");
                assert_eq!(calls[0].function.arguments, r#"{"path": "src/main.rs"}"#);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn accumulator_without_deltas_yields_empty_assistant() {
        let message = Accumulator::new().into_message();
        assert!(matches!(
            message,
            Message::Assistant {
                content: None,
                tool_calls: None
            }
        ));
    }
}