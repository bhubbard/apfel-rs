// ============================================================================
// handlers.rs — HTTP route handlers for OpenAI-compatible server
// Part of apfel-rs
// ============================================================================

use crate::backend::engine::{BackendEngine, GenerateRequest, StreamChunk};
use crate::backend::session::SessionManager;
use crate::core::context::{ContextConfig, ContextStrategy};
use crate::core::error::ApfelError;
use crate::core::json_stripper::JSONFenceStripper;
use crate::core::models::*;
use crate::core::responses_models::*;
use crate::core::stop_matcher::{StopMatchResult, StopSequenceMatcher};
use crate::mcp::client::MCPManager;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct AppState {
    pub(crate) engine: Arc<dyn BackendEngine>,
    pub(crate) mcp_manager: Option<Arc<MCPManager>>,
    pub(crate) cached_health: bytes::Bytes,
    pub(crate) cached_models: bytes::Bytes,
}

impl AppState {
    pub(crate) fn new(
        engine: Arc<dyn BackendEngine>,
        mcp_manager: Option<Arc<MCPManager>>,
    ) -> Self {
        let cached_health = Self::precompute_health(engine.as_ref());
        let cached_models = Self::precompute_models(engine.as_ref());
        Self {
            engine,
            mcp_manager,
            cached_health,
            cached_models,
        }
    }

    fn precompute_health(engine: &dyn BackendEngine) -> bytes::Bytes {
        let languages = engine.supported_languages();
        let mut health_map = serde_json::json!({
            "status": "ok",
            "model": "apple-foundationmodel",
            "on_device": true,
            "available": engine.is_available(),
            "context_size": engine.context_size(),
            "context_window_measured": engine.context_window_measured(),
            "languages": languages,
            "framework": "FoundationModels (macOS 26+)"
        });
        if let Some(adapter) = engine.adapter_path() {
            if let Some(obj) = health_map.as_object_mut() {
                obj.insert(
                    "adapter".to_string(),
                    serde_json::Value::String(adapter.to_string()),
                );
            }
        }
        let vec = serde_json::to_vec(&health_map).unwrap_or_default();
        bytes::Bytes::from(vec)
    }

    fn precompute_models(engine: &dyn BackendEngine) -> bytes::Bytes {
        let engine_context = engine.context_size();
        let engine_measured = engine.context_window_measured();
        let is_mlx = engine.model_name().contains("mlx");

        let (apple_context, apple_measured) = if !is_mlx {
            (engine_context, engine_measured)
        } else {
            (4096, false)
        };

        let (mlx_context, mlx_measured) = if is_mlx {
            (engine_context, engine_measured)
        } else {
            (8192, true)
        };

        let mut models = vec![
            ModelObject {
                id: "apple-foundationmodel".to_string(),
                object: "model".to_string(),
                created: 1718000000,
                owned_by: "apple".to_string(),
                context_window: apple_context,
                context_window_measured: apple_measured,
            },
            ModelObject {
                id: "apple-content-tagging".to_string(),
                object: "model".to_string(),
                created: 1718000000,
                owned_by: "apple".to_string(),
                context_window: apple_context,
                context_window_measured: apple_measured,
            },
            ModelObject {
                id: "gpt-4o-mini".to_string(), // alias for compatibility
                object: "model".to_string(),
                created: 1718000000,
                owned_by: "apple".to_string(),
                context_window: apple_context,
                context_window_measured: apple_measured,
            },
            ModelObject {
                id: "mlx-community/Qwen2.5-Coder-7B-Instruct-4bit".to_string(),
                object: "model".to_string(),
                created: 1718000000,
                owned_by: "mlx-community".to_string(),
                context_window: mlx_context,
                context_window_measured: mlx_measured,
            },
        ];

        if let Some(adapter_path) = engine.adapter_path() {
            let adapter_stem = std::path::Path::new(adapter_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("custom-adapter");
            let adapter_id = format!("{}:adapter-{}", engine.model_name(), adapter_stem);
            models.push(ModelObject {
                id: adapter_id,
                object: "model".to_string(),
                created: 1718000000,
                owned_by: "user-adapter".to_string(),
                context_window: engine_context,
                context_window_measured: engine_measured,
            });
        }

        let resp = ModelList {
            object: "list".to_string(),
            data: models,
        };
        let vec = serde_json::to_vec(&resp).unwrap_or_default();
        bytes::Bytes::from(vec)
    }
}

#[derive(serde::Serialize)]
struct ChunkView<'a> {
    id: &'a str,
    object: &'static str,
    created: i64,
    model: &'a str,
    choices: [ChoiceView<'a>; 1],
}

#[derive(serde::Serialize)]
struct ChoiceView<'a> {
    index: usize,
    delta: DeltaView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<&'a str>,
}

#[derive(serde::Serialize, Default)]
struct DeltaView<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
}

#[inline]
fn build_sse_chunk_bytes(
    buf: &mut Vec<u8>,
    stream_id: &str,
    created: i64,
    model_name: &str,
    content: Option<&str>,
    finish_reason: Option<&str>,
) -> bytes::Bytes {
    buf.clear();
    buf.extend_from_slice(b"data: ");
    let view = ChunkView {
        id: stream_id,
        object: "chat.completion.chunk",
        created,
        model: model_name,
        choices: [ChoiceView {
            index: 0,
            delta: DeltaView {
                role: None,
                content,
            },
            finish_reason,
        }],
    };
    let _ = serde_json::to_writer(&mut *buf, &view);
    buf.extend_from_slice(b"\n\n");
    bytes::Bytes::copy_from_slice(buf)
}

#[inline]
fn build_sse_chunk_done(
    buf: &mut Vec<u8>,
    stream_id: &str,
    created: i64,
    model_name: &str,
    finish_reason: &str,
) -> bytes::Bytes {
    buf.clear();
    buf.extend_from_slice(b"data: ");
    let view = ChunkView {
        id: stream_id,
        object: "chat.completion.chunk",
        created,
        model: model_name,
        choices: [ChoiceView {
            index: 0,
            delta: DeltaView::default(),
            finish_reason: Some(finish_reason),
        }],
    };
    let _ = serde_json::to_writer(&mut *buf, &view);
    buf.extend_from_slice(b"\n\ndata: [DONE]\n\n");
    bytes::Bytes::copy_from_slice(buf)
}

// MARK: - Health & Info

pub(crate) async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        state.cached_health.clone(),
    )
}

// MARK: - Prometheus Metrics

pub(crate) async fn metrics_handler() -> impl IntoResponse {
    let metrics_text = crate::core::metrics::ApfelMetrics::global().render_prometheus();
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate"),
        ],
        metrics_text,
    )
}

// MARK: - Models

pub(crate) async fn list_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        state.cached_models.clone(),
    )
}

// MARK: - Chat Completions

pub(crate) async fn chat_completions_handler(
    State(state): State<AppState>,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    let active_guard = crate::core::metrics::ApfelMetrics::global().start_request();
    let is_stream = req.stream.unwrap_or(false);

    // Resolve context config from request
    let strategy = req
        .x_context_strategy
        .as_deref()
        .and_then(|s| ContextStrategy::from_str(s).ok())
        .unwrap_or_default();

    let config = ContextConfig {
        strategy,
        max_turns: req.x_context_max_turns,
        output_reserve: req.x_context_output_reserve.unwrap_or(512),
        permissive: false,
    };

    let effective_max_tokens = match req.validate_max_tokens() {
        Ok(t) => t,
        Err(err) => {
            crate::core::metrics::ApfelMetrics::global().record_request(
                "/v1/chat/completions",
                400,
                active_guard.elapsed().as_secs_f64(),
            );
            return (StatusCode::BAD_REQUEST, Json(err.to_openai_json())).into_response();
        }
    };

    let session_mgr = SessionManager::new(state.engine.clone(), state.mcp_manager.clone());

    if is_stream {
        // Streaming SSE path
        let last_prompt = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user" || m.role == "tool")
            .map(|m| m.text_content())
            .unwrap_or_default();

        let system_prompt = req
            .messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n\n");

        let use_case = if req.model.to_lowercase().contains("tag")
            || req.model.to_lowercase().contains("classif")
        {
            Some("content_tagging".to_string())
        } else {
            None
        };

        let gen_req = GenerateRequest {
            prompt: last_prompt,
            system_prompt: if system_prompt.is_empty() {
                None
            } else {
                Some(system_prompt)
            },
            messages: Some(req.messages.clone()),
            temperature: req.temperature,
            top_p: req.top_p,
            max_tokens: effective_max_tokens,
            permissive: false,
            seed: req.seed,
            use_case,
        };

        let mut rx = match state.engine.stream_generate(&gen_req) {
            Ok(rx) => rx,
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/v1/chat/completions",
                    e.http_status(),
                    active_guard.elapsed().as_secs_f64(),
                );
                return (
                    StatusCode::from_u16(e.http_status())
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(e.to_openai_json()),
                )
                    .into_response();
            }
        };

        let stream_id = format!("chatcmpl-{}", Uuid::new_v4());
        let model_name = req.model.clone();

        let stop_seqs: Vec<String> = req
            .stop_sequences()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        let mut stop_matcher = if !stop_seqs.is_empty() {
            StopSequenceMatcher::new(stop_seqs).ok()
        } else {
            None
        };

        let prompt_tokens: usize = req
            .messages
            .iter()
            .map(|m| state.engine.count_tokens(&m.text_content()))
            .sum();

        let stream = async_stream::stream! {
            let _stream_guard = crate::core::metrics::ApfelMetrics::global().start_streaming();
            let created = chrono::Utc::now().timestamp();
            let mut sse_buf = Vec::with_capacity(256);
            let mut first_token_time = None;
            let mut output_tokens = 0usize;
            while let Some(chunk) = rx.recv().await {
                match chunk {
                    StreamChunk::Delta(delta_text) => {
                        if first_token_time.is_none() && !delta_text.is_empty() {
                            let ttft = active_guard.elapsed().as_secs_f64();
                            first_token_time = Some(ttft);
                            crate::core::metrics::ApfelMetrics::global().record_ttft(ttft);
                        }
                        output_tokens += 1;
                        if let Some(ref mut matcher) = stop_matcher {
                            match matcher.feed(&delta_text) {
                                StopMatchResult::Emit(text) => {
                                    if !text.is_empty() {
                                        yield Ok::<_, std::convert::Infallible>(build_sse_chunk_bytes(
                                            &mut sse_buf,
                                            &stream_id,
                                            created,
                                            &model_name,
                                            Some(&text),
                                            None,
                                        ));
                                    }
                                }
                                StopMatchResult::Holding => {}
                                StopMatchResult::Matched { emitted, .. } => {
                                    if !emitted.is_empty() {
                                        yield Ok(build_sse_chunk_bytes(
                                            &mut sse_buf,
                                            &stream_id,
                                            created,
                                            &model_name,
                                            Some(&emitted),
                                            None,
                                        ));
                                    }
                                    yield Ok(build_sse_chunk_done(
                                        &mut sse_buf,
                                        &stream_id,
                                        created,
                                        &model_name,
                                        "stop",
                                    ));
                                    break;
                                }
                            }
                        } else if !delta_text.is_empty() {
                            yield Ok::<_, std::convert::Infallible>(build_sse_chunk_bytes(
                                &mut sse_buf,
                                &stream_id,
                                created,
                                &model_name,
                                Some(&delta_text),
                                None,
                            ));
                        }
                    }
                    StreamChunk::Done { finish_reason } => {
                        let duration = active_guard.elapsed().as_secs_f64();
                        let tps = if duration > 0.0 { (output_tokens as f64) / duration } else { 0.0 };
                        crate::core::metrics::ApfelMetrics::global().record_tokens(prompt_tokens, output_tokens, tps);
                        crate::core::metrics::ApfelMetrics::global().record_request("/v1/chat/completions", 200, duration);
                        if let Some(ref mut matcher) = stop_matcher {
                            let flushed = matcher.flush();
                            if !flushed.is_empty() {
                                yield Ok(build_sse_chunk_bytes(
                                    &mut sse_buf,
                                    &stream_id,
                                    created,
                                    &model_name,
                                    Some(&flushed),
                                    None,
                                ));
                            }
                        }
                        yield Ok(build_sse_chunk_done(
                            &mut sse_buf,
                            &stream_id,
                            created,
                            &model_name,
                            &finish_reason,
                        ));
                        break;
                    }
                    StreamChunk::Error(e) => {
                        crate::core::metrics::ApfelMetrics::global().record_request(
                            "/v1/chat/completions",
                            e.http_status(),
                            active_guard.elapsed().as_secs_f64(),
                        );
                        let err_json = serde_json::to_string(&e.to_openai_json()).unwrap_or_default();
                        yield Ok(bytes::Bytes::from(format!("data: {}\n\ndata: [DONE]\n\n", err_json)));
                        break;
                    }
                }
            }
        };

        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from_stream(stream))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())
            .into_response()
    } else {
        // Non-streaming path with full MCP loop
        let effective_tools = match &req.tool_choice {
            Some(crate::core::models::ToolChoice::Mode(m)) if m == "none" => None,
            _ => req.tools.as_deref(),
        };

        let use_case = if req.model.to_lowercase().contains("tag")
            || req.model.to_lowercase().contains("classif")
        {
            Some("content_tagging".to_string())
        } else {
            None
        };

        let result = match session_mgr
            .process_messages_with_use_case(
                &req.messages,
                effective_tools,
                &config,
                req.temperature,
                req.top_p,
                effective_max_tokens,
                req.seed,
                use_case,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/v1/chat/completions",
                    e.http_status(),
                    active_guard.elapsed().as_secs_f64(),
                );
                return (
                    StatusCode::from_u16(e.http_status())
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(e.to_openai_json()),
                )
                    .into_response();
            }
        };

        let mut final_content = if let Some(rf) = &req.response_format {
            if rf.format_type == "json_object" || rf.format_type == "json_schema" {
                JSONFenceStripper::strip(&result.content).to_string()
            } else {
                result.content
            }
        } else {
            result.content
        };
        let mut final_finish_reason = result.finish_reason;

        let stop_seqs = req.stop_sequences();
        if !stop_seqs.is_empty() {
            for seq in stop_seqs {
                if let Some(pos) = final_content.find(seq) {
                    final_content.truncate(pos);
                    final_finish_reason = "stop".to_string();
                    break;
                }
            }
        }

        let prompt_tokens = req
            .messages
            .iter()
            .map(|m| state.engine.count_tokens(&m.text_content()))
            .sum();
        let completion_tokens = state.engine.count_tokens(&final_content);

        let resp = ChatCompletionResponse {
            id: format!("chatcmpl-{}", Uuid::new_v4()),
            object: "chat.completion".to_string(),
            created: chrono::Utc::now().timestamp(),
            model: req.model,
            choices: vec![ChatCompletionChoice {
                index: 0,
                message: OpenAIMessage::assistant(final_content),
                finish_reason: final_finish_reason,
            }],
            usage: Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
            },
        };

        let duration = active_guard.elapsed().as_secs_f64();
        let tps = if duration > 0.0 {
            (completion_tokens as f64) / duration
        } else {
            0.0
        };
        crate::core::metrics::ApfelMetrics::global().record_tokens(
            prompt_tokens,
            completion_tokens,
            tps,
        );
        crate::core::metrics::ApfelMetrics::global().record_request(
            "/v1/chat/completions",
            200,
            duration,
        );

        Json(resp).into_response()
    }
}

// MARK: - Responses Endpoint (/v1/responses)

pub(crate) async fn responses_handler(
    State(state): State<AppState>,
    Json(req): Json<ResponsesRequest>,
) -> Response {
    let active_guard = crate::core::metrics::ApfelMetrics::global().start_request();
    if req.background == Some(true) {
        crate::core::metrics::ApfelMetrics::global().record_request(
            "/v1/responses",
            501,
            active_guard.elapsed().as_secs_f64(),
        );
        let err =
            ApfelError::NotImplemented("background=true is not supported on-device".to_string());
        return (StatusCode::NOT_IMPLEMENTED, Json(err.to_openai_json())).into_response();
    }
    if req.previous_response_id.is_some() {
        crate::core::metrics::ApfelMetrics::global().record_request(
            "/v1/responses",
            501,
            active_guard.elapsed().as_secs_f64(),
        );
        let err = ApfelError::NotImplemented(
            "previous_response_id is not supported (server is stateless)".to_string(),
        );
        return (StatusCode::NOT_IMPLEMENTED, Json(err.to_openai_json())).into_response();
    }

    let mut messages = Vec::new();
    if let Some(instructions) = req.instructions {
        messages.push(OpenAIMessage::system(instructions));
    }

    match req.input {
        Some(ResponsesInput::Text(t)) => {
            messages.push(OpenAIMessage::user(t));
        }
        Some(ResponsesInput::Items(items)) => {
            for item in items {
                let role = item.role.unwrap_or_else(|| "user".to_string());
                let text = match item.content {
                    Some(serde_json::Value::String(s)) => s,
                    Some(v) => serde_json::to_string(&v).unwrap_or_default(),
                    None => String::new(),
                };
                messages.push(OpenAIMessage {
                    role,
                    content: Some(MessageContent::Text(text)),
                    name: None,
                    tool_call_id: None,
                    tool_calls: None,
                });
            }
        }
        None => {
            messages.push(OpenAIMessage::user(""));
        }
    }

    let session_mgr = SessionManager::new(state.engine.clone(), state.mcp_manager.clone());
    let config = ContextConfig::default();

    let result = match session_mgr
        .process_messages(
            &messages,
            None,
            &config,
            req.temperature,
            req.top_p,
            req.max_output_tokens,
            None,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            crate::core::metrics::ApfelMetrics::global().record_request(
                "/v1/responses",
                e.http_status(),
                active_guard.elapsed().as_secs_f64(),
            );
            return (
                StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(e.to_openai_json()),
            )
                .into_response();
        }
    };

    let input_tokens = messages
        .iter()
        .map(|m| state.engine.count_tokens(&m.text_content()))
        .sum();
    let output_tokens = state.engine.count_tokens(&result.content);

    let resp = ResponsesResponse {
        id: format!("resp-{}", Uuid::new_v4()),
        object: "response".to_string(),
        created_at: chrono::Utc::now().timestamp(),
        model: req
            .model
            .unwrap_or_else(|| "apple-foundationmodel".to_string()),
        status: "completed".to_string(),
        output: vec![ResponsesOutputItem::Message {
            id: format!("msg-{}", Uuid::new_v4()),
            role: "assistant".to_string(),
            content: vec![ResponsesOutputContent::Text {
                text: result.content,
            }],
        }],
        usage: ResponsesUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
        },
    };

    let duration = active_guard.elapsed().as_secs_f64();
    let tps = if duration > 0.0 {
        (output_tokens as f64) / duration
    } else {
        0.0
    };
    crate::core::metrics::ApfelMetrics::global().record_tokens(input_tokens, output_tokens, tps);
    crate::core::metrics::ApfelMetrics::global().record_request("/v1/responses", 200, duration);

    Json(resp).into_response()
}

// MARK: - Responses Input Tokens Endpoint (/v1/responses/input_tokens)

pub(crate) async fn responses_input_tokens_handler(
    State(state): State<AppState>,
    Json(req): Json<ResponsesRequest>,
) -> Response {
    let mut total_tokens = 0;

    if let Some(instructions) = &req.instructions {
        if !instructions.is_empty() {
            total_tokens += state.engine.count_tokens(instructions);
        }
    }

    match &req.input {
        Some(ResponsesInput::Text(t)) => {
            if !t.is_empty() {
                total_tokens += state.engine.count_tokens(t);
            }
        }
        Some(ResponsesInput::Items(items)) => {
            for item in items {
                let text = match &item.content {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(v) => serde_json::to_string(v).unwrap_or_default(),
                    None => String::new(),
                };
                if !text.is_empty() {
                    total_tokens += state.engine.count_tokens(&text);
                }
            }
        }
        None => {}
    }

    if let Some(tools) = &req.tools {
        for tool in tools {
            let tool_str = serde_json::to_string(tool).unwrap_or_default();
            if !tool_str.is_empty() {
                total_tokens += state.engine.count_tokens(&tool_str);
            }
        }
    }

    let resp = ResponsesInputTokensResponse::new(total_tokens);
    Json(resp).into_response()
}

// ============================================================================
// Embedding & Ollama Handlers (Phases 2 & 3)
// ============================================================================

fn compute_text_embedding(text: &str, dims: usize) -> Vec<f32> {
    let mut vec = vec![0.0f32; dims];
    for (i, word) in text.split_whitespace().enumerate() {
        let mut h = 2166136261u32;
        for b in word.bytes() {
            h ^= b.to_ascii_lowercase() as u32;
            h = h.wrapping_mul(16777619);
        }
        let idx = (h as usize) % dims;
        vec[idx] += 1.0 / (1.0 + i as f32 * 0.05);
    }
    let norm_sq: f32 = vec.iter().map(|x| x * x).sum();
    let norm = norm_sq.sqrt();
    if norm > 1e-9 {
        let inv = 1.0 / norm;
        for x in vec.iter_mut() {
            *x *= inv;
        }
    }
    vec
}

pub(crate) async fn embeddings_handler(
    State(state): State<AppState>,
    Json(req): Json<EmbeddingRequest>,
) -> Response {
    let active_guard = crate::core::metrics::ApfelMetrics::global().start_request();
    let inputs = req.input.to_vec();
    let mut total_tokens = 0;
    let mut data = Vec::with_capacity(inputs.len());

    for (index, text) in inputs.iter().enumerate() {
        let tokens = state.engine.count_tokens(text);
        total_tokens += tokens;
        let embedding = compute_text_embedding(text, 384);
        data.push(EmbeddingObject {
            object: "embedding".to_string(),
            index,
            embedding,
        });
    }

    let resp = EmbeddingResponse {
        object: "list".to_string(),
        data,
        model: req.model,
        usage: Usage {
            prompt_tokens: total_tokens,
            completion_tokens: 0,
            total_tokens,
        },
    };

    let duration = active_guard.elapsed().as_secs_f64();
    crate::core::metrics::ApfelMetrics::global().record_tokens(total_tokens, 0, 0.0);
    crate::core::metrics::ApfelMetrics::global().record_request("/v1/embeddings", 200, duration);

    Json(resp).into_response()
}

pub(crate) async fn ollama_version_handler() -> impl IntoResponse {
    Json(serde_json::json!({
        "version": "0.1.4"
    }))
}

pub(crate) async fn ollama_show_handler(
    State(_state): State<AppState>,
    Json(_req): Json<OllamaShowRequest>,
) -> impl IntoResponse {
    Json(serde_json::json!({
        "license": "Apple Intelligence On-Device License / FoundationModels",
        "modelfile": "# Modelfile for on-device FoundationModels\nFROM apple-intelligence",
        "parameters": "context_length 8192",
        "template": "{{ .System }}\n{{ .Prompt }}",
        "details": {
            "parent_model": "",
            "format": "apple-intelligence",
            "family": "foundation",
            "families": ["foundation"],
            "parameter_size": "3B",
            "quantization_level": "none"
        }
    }))
}

pub(crate) async fn ollama_tags_handler(State(_state): State<AppState>) -> Response {
    let models = vec![
        OllamaModelTag {
            name: "apple-intelligence".to_string(),
            modified_at: chrono::Utc::now().to_rfc3339(),
            size: 4096000000,
        },
        OllamaModelTag {
            name: "mlx-qwen2.5-coder".to_string(),
            modified_at: chrono::Utc::now().to_rfc3339(),
            size: 4200000000,
        },
    ];
    Json(OllamaTagsResponse { models }).into_response()
}

pub(crate) async fn ollama_ps_handler(State(_state): State<AppState>) -> impl IntoResponse {
    let models = vec![serde_json::json!({
        "name": "apple-intelligence",
        "model": "apple-intelligence",
        "size": 4096000000u64,
        "digest": "apple-foundationmodel",
        "details": {
            "parent_model": "",
            "format": "apple-intelligence",
            "family": "foundation",
            "families": ["foundation"],
            "parameter_size": "3B",
            "quantization_level": "none"
        },
        "expires_at": "0001-01-01T00:00:00Z",
        "size_vram": 4096000000u64
    })];
    Json(serde_json::json!({ "models": models }))
}

pub(crate) async fn ollama_chat_handler(
    State(state): State<AppState>,
    Json(req): Json<OllamaChatRequest>,
) -> Response {
    let active_guard = crate::core::metrics::ApfelMetrics::global().start_request();
    let should_stream = req.stream.unwrap_or(true);
    let mut prompt = String::new();
    for m in &req.messages {
        prompt.push_str(&format!("{}: {}\n", m.role, m.text_content()));
    }
    let gen_req = GenerateRequest {
        prompt,
        system_prompt: None,
        messages: Some(req.messages),
        temperature: None,
        top_p: None,
        max_tokens: Some(512),
        permissive: true,
        seed: None,
        use_case: None,
    };

    if !should_stream {
        match state.engine.generate(&gen_req) {
            Ok(res) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/chat",
                    200,
                    active_guard.elapsed().as_secs_f64(),
                );
                Json(serde_json::json!({
                    "model": req.model,
                    "message": {
                        "role": "assistant",
                        "content": res.content
                    },
                    "done": true
                }))
                .into_response()
            }
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/chat",
                    500,
                    active_guard.elapsed().as_secs_f64(),
                );
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
            }
        }
    } else {
        let mut rx = match state.engine.stream_generate(&gen_req) {
            Ok(rx) => rx,
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/chat",
                    500,
                    active_guard.elapsed().as_secs_f64(),
                );
                return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
            }
        };

        let model = req.model.clone();
        let stream = async_stream::stream! {
            let _stream_guard = crate::core::metrics::ApfelMetrics::global().start_streaming();
            while let Some(chunk) = rx.recv().await {
                match chunk {
                    StreamChunk::Delta(delta) => {
                        let line = serde_json::json!({
                            "model": model,
                            "message": {
                                "role": "assistant",
                                "content": delta
                            },
                            "done": false
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok::<_, std::convert::Infallible>(serialized);
                    }
                    StreamChunk::Done { .. } => {
                        crate::core::metrics::ApfelMetrics::global().record_request(
                            "/api/chat",
                            200,
                            active_guard.elapsed().as_secs_f64(),
                        );
                        let line = serde_json::json!({
                            "model": model,
                            "done": true,
                            "done_reason": "stop"
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok(serialized);
                        break;
                    }
                    StreamChunk::Error(e) => {
                        crate::core::metrics::ApfelMetrics::global().record_request(
                            "/api/chat",
                            500,
                            active_guard.elapsed().as_secs_f64(),
                        );
                        let line = serde_json::json!({
                            "model": model,
                            "error": e.to_string(),
                            "done": true
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok(serialized);
                        break;
                    }
                }
            }
        };

        Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

pub(crate) async fn ollama_generate_handler(
    State(state): State<AppState>,
    Json(req): Json<OllamaGenerateRequest>,
) -> Response {
    let active_guard = crate::core::metrics::ApfelMetrics::global().start_request();
    let should_stream = req.stream.unwrap_or(true);
    let gen_req = GenerateRequest {
        prompt: req.prompt,
        system_prompt: None,
        messages: None,
        temperature: None,
        top_p: None,
        max_tokens: Some(512),
        permissive: true,
        seed: None,
        use_case: None,
    };

    if !should_stream {
        match state.engine.generate(&gen_req) {
            Ok(res) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/generate",
                    200,
                    active_guard.elapsed().as_secs_f64(),
                );
                Json(serde_json::json!({
                    "model": req.model,
                    "response": res.content,
                    "done": true
                }))
                .into_response()
            }
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/generate",
                    500,
                    active_guard.elapsed().as_secs_f64(),
                );
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
            }
        }
    } else {
        let mut rx = match state.engine.stream_generate(&gen_req) {
            Ok(rx) => rx,
            Err(e) => {
                crate::core::metrics::ApfelMetrics::global().record_request(
                    "/api/generate",
                    500,
                    active_guard.elapsed().as_secs_f64(),
                );
                return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
            }
        };

        let model = req.model.clone();
        let stream = async_stream::stream! {
            let _stream_guard = crate::core::metrics::ApfelMetrics::global().start_streaming();
            while let Some(chunk) = rx.recv().await {
                match chunk {
                    StreamChunk::Delta(delta) => {
                        let line = serde_json::json!({
                            "model": model,
                            "response": delta,
                            "done": false
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok::<_, std::convert::Infallible>(serialized);
                    }
                    StreamChunk::Done { .. } => {
                        crate::core::metrics::ApfelMetrics::global().record_request(
                            "/api/generate",
                            200,
                            active_guard.elapsed().as_secs_f64(),
                        );
                        let line = serde_json::json!({
                            "model": model,
                            "done": true,
                            "done_reason": "stop"
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok(serialized);
                        break;
                    }
                    StreamChunk::Error(e) => {
                        crate::core::metrics::ApfelMetrics::global().record_request(
                            "/api/generate",
                            500,
                            active_guard.elapsed().as_secs_f64(),
                        );
                        let line = serde_json::json!({
                            "model": model,
                            "error": e.to_string(),
                            "done": true
                        });
                        let mut serialized = serde_json::to_string(&line).unwrap_or_default();
                        serialized.push('\n');
                        yield Ok(serialized);
                        break;
                    }
                }
            }
        };

        Response::builder()
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONNECTION, "keep-alive")
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}
