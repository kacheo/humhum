//! Anthropic cloud cleanup provider (BYOK).
//!
//! Same shape as [`super::openai`]: built with
//! `Anthropic::<DynamicModel>::builder().model_name(..).api_key(..).base_url(..).build()`
//! then driven through the shared `run_cleanup` helper. Newer models use direct
//! Messages API requests for thinking settings not exposed by aisdk 0.5.2.

use std::future::Future;
use std::pin::Pin;

use aisdk::core::DynamicModel;
use aisdk::providers::Anthropic;

use super::{
    build_prompt, map_aisdk_error, run_cleanup, CleanupAggressiveness, CleanupError,
    CleanupProvider,
};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn is_new_preset(model: &str) -> bool {
    matches!(model, "claude-haiku-5-5" | "claude-sonnet-5-5")
}

pub(super) fn api_version(model: &str) -> &'static str {
    if is_new_preset(model) {
        "2026-10-21"
    } else {
        "2023-06-01"
    }
}

/// Apply the same low-latency settings to cleanup and credential verification.
/// Haiku's adaptive thinking shares max_tokens with the visible answer; reserve
/// headroom so short dictations can still produce text. Sonnet supports skipping
/// up-front thinking entirely, even though `disabled` is no longer accepted.
pub(super) fn configure_request(model: &str, body: &mut serde_json::Value) {
    let thinking = match model {
        "claude-haiku-5-5" => {
            body["max_tokens"] = serde_json::json!(body["max_tokens"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1024));
            "adaptive"
        }
        "claude-sonnet-5-5" => "between_tools",
        _ => return,
    };
    body["thinking"] = serde_json::json!({"type": thinking});
    body["output_config"] = serde_json::json!({"effort": "low"});
}

/// Cloud cleanup via Anthropic. `base_url` is overridable for tests. Never logs
/// the key or transcript.
pub struct AnthropicProvider {
    pub api_key: String,
    pub model: String,
    pub base_url: String,
    pub aggressiveness: CleanupAggressiveness,
}

impl CleanupProvider for AnthropicProvider {
    fn clean<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<String, CleanupError>> {
        Box::pin(async move {
            if is_new_preset(&self.model) {
                return self.clean_messages(text).await;
            }
            let model = Anthropic::<DynamicModel>::builder()
                .model_name(&self.model)
                .api_key(&self.api_key)
                .base_url(&self.base_url)
                .build()
                .map_err(map_aisdk_error)?;
            run_cleanup(model, build_prompt(self.aggressiveness), text, true).await
        })
    }
}

impl AnthropicProvider {
    async fn clean_messages(&self, text: &str) -> Result<String, CleanupError> {
        use super::{estimate_max_output_tokens, usage, validate_output, CLEANUP_TIMEOUT};

        let mut body = serde_json::json!({
            "model": self.model,
            "system": build_prompt(self.aggressiveness),
            "messages": [{"role": "user", "content": text}],
            "max_tokens": estimate_max_output_tokens(text)
        });
        configure_request(&self.model, &mut body);
        let cap = body["max_tokens"].as_u64().unwrap() as u32;
        let client = reqwest::Client::builder()
            .timeout(CLEANUP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| CleanupError::Unavailable("client error".into()))?;
        let response = client
            .post(format!("{}/messages", self.base_url.trim_end_matches('/')))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", api_version(&self.model))
            .json(&body)
            .send()
            .await
            .map_err(|_| CleanupError::Unavailable("network or timeout".into()))?;
        if !response.status().is_success() {
            return Err(super::http_error(response.status()));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|_| CleanupError::Unavailable("invalid response".into()))?;
        let input_tokens = body["usage"]["input_tokens"].as_u64().map(|count| {
            count
                .saturating_add(
                    body["usage"]["cache_creation_input_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                )
                .saturating_add(
                    body["usage"]["cache_read_input_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                )
        });
        let output_tokens = body["usage"]["output_tokens"].as_u64();
        usage::report(usage::TokenCounts {
            input_tokens,
            output_tokens,
        });
        // Reject refusals and incomplete results even when they contain text.
        if body["stop_reason"] != "end_turn" {
            return Err(CleanupError::Unavailable("incomplete response".into()));
        }
        let cleaned = body["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<String>();
        validate_output(
            text,
            cleaned,
            output_tokens.and_then(|n| usize::try_from(n).ok()),
            cap,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_presets_use_compatible_requests_and_extract_only_text() {
        for (model, thinking, cap) in [
            ("claude-haiku-5-5", "adaptive", 1094),
            ("claude-sonnet-5-5", "between_tools", 70),
        ] {
            let mut server = mockito::Server::new_async().await;
            let request = server
                .mock("POST", "/messages")
                .match_header("x-api-key", "sk-ant")
                .match_header("anthropic-version", "2026-10-21")
                .match_body(mockito::Matcher::Json(serde_json::json!({
                    "model": model,
                    "system": build_prompt(CleanupAggressiveness::Standard),
                    "messages": [{"role": "user", "content": "messy input here"}],
                    "max_tokens": cap,
                    "thinking": {"type": thinking},
                    "output_config": {"effort": "low"}
                })))
                .with_status(200)
                .with_body(r#"{"content":[{"type":"thinking","thinking":"private","signature":"sig"},{"type":"text","text":"Cleaned "},{"type":"text","text":"input."}],"stop_reason":"end_turn","usage":{"input_tokens":7,"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"output_tokens":20}}"#)
                .create_async()
                .await;
            let mut provider = provider(format!("{}/", server.url()));
            provider.model = model.into();
            let (result, attempt) =
                super::super::usage::measure(&provider, "messy input here").await;
            assert_eq!(result.unwrap(), "Cleaned input.");
            let counts = attempt.unwrap().counts;
            assert_eq!(counts.input_tokens, Some(15));
            assert_eq!(counts.output_tokens, Some(20));
            request.assert_async().await;
        }
    }

    #[tokio::test]
    async fn new_presets_reject_unusable_outputs_but_keep_usage() {
        for model in ["claude-haiku-5-5", "claude-sonnet-5-5"] {
            for (content, stop_reason) in [
                (
                    serde_json::json!([{"type":"text","text":"Partial"}]),
                    "max_tokens",
                ),
                (
                    serde_json::json!([{"type":"thinking","thinking":"private"}]),
                    "end_turn",
                ),
                (
                    serde_json::json!([{"type":"text","text":"I cannot help."}]),
                    "refusal",
                ),
            ] {
                let mut server = mockito::Server::new_async().await;
                let request = server
                    .mock("POST", "/messages")
                    .with_status(200)
                    .with_body(
                        serde_json::json!({
                            "content": content, "stop_reason": stop_reason,
                            "usage": {"input_tokens":7,"output_tokens":20}
                        })
                        .to_string(),
                    )
                    .create_async()
                    .await;
                let mut provider = provider(server.url());
                provider.model = model.into();
                let (result, attempt) =
                    super::super::usage::measure(&provider, "messy input here").await;
                assert_eq!(result.unwrap_err().code(), "unavailable");
                assert_eq!(attempt.unwrap().counts.output_tokens, Some(20));
                request.assert_async().await;
            }
        }
    }

    #[tokio::test]
    async fn new_presets_map_http_errors() {
        for model in ["claude-haiku-5-5", "claude-sonnet-5-5"] {
            for (status, code) in [
                (401, "key_rejected"),
                (403, "key_rejected"),
                (404, "model_not_found"),
                (500, "unavailable"),
            ] {
                let mut server = mockito::Server::new_async().await;
                let request = server
                    .mock("POST", "/messages")
                    .with_status(status)
                    .create_async()
                    .await;
                let mut provider = provider(server.url());
                provider.model = model.into();
                assert_eq!(
                    provider.clean("messy input here").await.unwrap_err().code(),
                    code
                );
                request.assert_async().await;
            }
        }
    }

    fn provider(base_url: String) -> AnthropicProvider {
        AnthropicProvider {
            api_key: "sk-ant".to_string(),
            model: "claude-haiku-4-5-20251001".to_string(),
            base_url,
            aggressiveness: CleanupAggressiveness::Standard,
        }
    }

    // Error mapping is the logic we own (the success body shape is aisdk-internal
    // — asserted at the dispatch/pipeline layer with a stub provider).

    /// 200 success exercises aisdk's real `/v1/messages` request→parse→`.text()`.
    #[tokio::test]
    async fn ok_200_returns_cleaned_text() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"id":"msg_1","content":[{"type":"text","text":"CLEANED ANT"}],"model":"claude-haiku-4-5-20251001","stop_reason":"end_turn","type":"message","usage":{"cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"cache_creation_input_tokens":3,"cache_read_input_tokens":5,"input_tokens":1,"output_tokens":1,"service_tier":"standard"}}"#;
        server
            .mock("POST", mockito::Matcher::Any)
            .match_body(mockito::Matcher::PartialJson(
                serde_json::json!({"model": "claude-sonnet-4-6"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;
        let mut provider = provider(server.url());
        provider.model = "claude-sonnet-4-6".into();
        let (out, attempt) = super::super::usage::measure(&provider, "messy input").await;
        assert_eq!(out.unwrap(), "CLEANED ANT");
        assert_eq!(attempt.unwrap().counts.input_tokens, Some(9));
    }

    #[tokio::test]
    async fn unauthorized_401_is_key_rejected() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", mockito::Matcher::Any)
            .with_status(401)
            .create_async()
            .await;
        let err = provider(server.url()).clean("hi").await.unwrap_err();
        assert_eq!(err.code(), "key_rejected");
    }

    #[tokio::test]
    async fn forbidden_403_is_key_rejected() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", mockito::Matcher::Any)
            .with_status(403)
            .create_async()
            .await;
        let err = provider(server.url()).clean("hi").await.unwrap_err();
        assert_eq!(err.code(), "key_rejected");
    }

    #[tokio::test]
    async fn server_error_500_is_unavailable() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", mockito::Matcher::Any)
            .with_status(500)
            .create_async()
            .await;
        let err = provider(server.url()).clean("hi").await.unwrap_err();
        assert_eq!(err.code(), "unavailable");
    }

    #[tokio::test]
    async fn connection_refused_is_unavailable() {
        let err = provider("http://127.0.0.1:1".to_string())
            .clean("hi")
            .await
            .unwrap_err();
        assert_eq!(err.code(), "unavailable");
    }
}
