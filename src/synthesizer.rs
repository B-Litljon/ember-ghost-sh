use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use futures::FutureExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::budget::{compute_call_cost_usd, BudgetLedger, CallSample, PersistedBudget};
use crate::prompt::{
    build_dynamic_user_turn_full, ghost_response_format, GhostPrediction, RollingHistory,
};

pub fn max_safe_prompt_tokens_est(provider: ProviderKind) -> usize {
    match provider {
        ProviderKind::MetaMuse | ProviderKind::OpenAiCompat => 185_000,
        ProviderKind::HuggingFace => 48_000,
        ProviderKind::Local => 24_000,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    MetaMuse,
    Local,
    HuggingFace,
    OpenAiCompat,
}

impl ProviderKind {
    pub fn as_badge_str(self) -> &'static str {
        match self {
            Self::MetaMuse => "META",
            Self::Local => "LOCAL",
            Self::HuggingFace => "HF",
            Self::OpenAiCompat => "API",
        }
    }

    pub fn is_hackathon_muse(self) -> bool {
        matches!(self, Self::MetaMuse)
    }
}

#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_url: Option<String>,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub provider: ProviderKind,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub auth_optional: bool,
    pub model: String,
    pub auto_discover_local_model: bool,
    pub instruction_role: &'static str,
    pub reasoning_effort: Option<String>,
    pub disable_thinking_kwarg: bool,
    pub response_format_fallback: bool,
    pub zero_cost: bool,
    pub max_tokens: u32,
    pub timeout_secs: u64,
    pub debounce_ms: u64,
}

pub fn normalize_chat_completions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn non_empty(val: Option<String>) -> Option<String> {
    val.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn env_debounce_ms<F>(env_fn: &F) -> u64
where
    F: Fn(&str) -> Option<String>,
{
    non_empty(env_fn("EMBER_DEBOUNCE_MS"))
        .and_then(|v| v.parse::<u64>().ok())
        .map(|ms| ms.clamp(150, 3_000))
        .unwrap_or(550)
}

fn is_local_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("127.0.0.1") || lower.contains("localhost") || lower.contains("172.17.0.1")
}

fn read_hf_token_file() -> Option<String> {
    let base = std::env::var("HF_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".cache").join("huggingface"))
        })?;
    let raw = std::fs::read_to_string(base.join("token")).ok()?;
    non_empty(Some(raw))
}

fn read_meta_api_key_file() -> Option<String> {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    let raw = std::fs::read_to_string(base.join("ember-ghost-sh").join("meta_api_key")).ok()?;
    non_empty(Some(raw))
}

impl BackendConfig {
    pub fn from_cli_and_env(cli: &CliOverrides) -> Result<Self> {
        let hf_token_file = read_hf_token_file();
        let meta_key_file = read_meta_api_key_file();
        Self::resolve_with(cli, |k| std::env::var(k).ok(), hf_token_file, meta_key_file)
    }

    #[allow(dead_code)]
    pub fn meta_muse_from_env() -> Self {
        let meta_only = CliOverrides {
            provider: Some("meta".to_string()),
            ..CliOverrides::default()
        };
        Self::resolve_with(&meta_only, |k| std::env::var(k).ok(), None, None)
            .expect("MetaMuse config must resolve")
    }

    pub fn resolve_with<F>(
        cli: &CliOverrides,
        env_fn: F,
        hf_token_file: Option<String>,
        meta_key_file: Option<String>,
    ) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get_env = |key: &str| non_empty(env_fn(key));
        let url_override = non_empty(cli.api_url.clone()).or_else(|| get_env("EMBER_API_URL"));
        let model_override = non_empty(cli.model.clone()).or_else(|| get_env("EMBER_MODEL"));
        let provider_override =
            non_empty(cli.provider.clone()).or_else(|| get_env("EMBER_PROVIDER"));

        let provider = if let Some(raw) = provider_override {
            match raw.to_ascii_lowercase().as_str() {
                "meta" | "muse" => ProviderKind::MetaMuse,
                "local" | "llamacpp" | "llama.cpp" | "ollama" => ProviderKind::Local,
                "hf" | "huggingface" => ProviderKind::HuggingFace,
                "openai" | "custom" | "api" => ProviderKind::OpenAiCompat,
                other => {
                    bail!(
                        "Unknown provider '{}': expected meta, local, hf, or openai",
                        other
                    )
                }
            }
        } else if url_override.as_deref().is_some_and(is_local_url) {
            ProviderKind::Local
        } else if url_override
            .as_deref()
            .is_some_and(|u| u.to_ascii_lowercase().contains("huggingface.co"))
        {
            ProviderKind::HuggingFace
        } else if model_override
            .as_deref()
            .is_some_and(|m| m != "muse-ember-1.0")
        {
            ProviderKind::OpenAiCompat
        } else {
            ProviderKind::MetaMuse
        };

        let explicit_key = non_empty(cli.api_key.clone()).or_else(|| get_env("EMBER_API_KEY"));
        let debounce_ms = env_debounce_ms(&env_fn);

        match provider {
            ProviderKind::MetaMuse => {
                if let Some(ref m) = model_override {
                    if m != "muse-ember-1.0" {
                        bail!(
                            "Meta Muse mode only supports model 'muse-ember-1.0' (got '{}'). Pass --provider openai, --local, or --hf for other models.",
                            m
                        );
                    }
                }
                let endpoint = url_override
                    .map(|u| normalize_chat_completions_url(&u))
                    .unwrap_or_else(|| "https://api.meta.ai/v1/chat/completions".to_string());
                let api_key = explicit_key
                    .or_else(|| get_env("MODEL_API_KEY"))
                    .or_else(|| get_env("META_API_KEY"))
                    .or_else(|| non_empty(meta_key_file));

                Ok(Self {
                    provider,
                    endpoint,
                    api_key,
                    auth_optional: false,
                    model: "muse-ember-1.0".to_string(),
                    auto_discover_local_model: false,
                    instruction_role: "developer",
                    reasoning_effort: Some("minimal".to_string()),
                    disable_thinking_kwarg: false,
                    response_format_fallback: false,
                    zero_cost: false,
                    max_tokens: 1024,
                    timeout_secs: 10,
                    debounce_ms,
                })
            }
            ProviderKind::Local => {
                let endpoint = url_override
                    .map(|u| normalize_chat_completions_url(&u))
                    .unwrap_or_else(|| "http://127.0.0.1:8015/v1/chat/completions".to_string());
                let api_key = explicit_key.or_else(|| get_env("OPENAI_API_KEY"));
                let auto_discover_local_model = model_override.is_none();
                let model = model_override.unwrap_or_else(|| "lfm3-vl-2b".to_string());

                Ok(Self {
                    provider,
                    endpoint,
                    api_key,
                    auth_optional: true,
                    model,
                    auto_discover_local_model,
                    instruction_role: "system",
                    reasoning_effort: get_env("EMBER_REASONING_EFFORT"),
                    disable_thinking_kwarg: get_env("EMBER_ENABLE_THINKING").as_deref()
                        != Some("1"),
                    response_format_fallback: true,
                    zero_cost: true,
                    max_tokens: 256,
                    timeout_secs: 25,
                    debounce_ms,
                })
            }
            ProviderKind::HuggingFace => {
                let endpoint = url_override
                    .map(|u| normalize_chat_completions_url(&u))
                    .unwrap_or_else(|| {
                        "https://router.huggingface.co/v1/chat/completions".to_string()
                    });
                let api_key = explicit_key
                    .or_else(|| get_env("HF_TOKEN"))
                    .or_else(|| get_env("HUGGINGFACE_HUB_TOKEN"))
                    .or_else(|| non_empty(hf_token_file));
                let auth_optional = is_local_url(&endpoint);
                let model = model_override
                    .unwrap_or_else(|| "Qwen/Qwen2.5-Coder-1.5B-Instruct".to_string());

                Ok(Self {
                    provider,
                    endpoint,
                    api_key,
                    auth_optional,
                    model,
                    auto_discover_local_model: false,
                    instruction_role: "system",
                    reasoning_effort: get_env("EMBER_REASONING_EFFORT"),
                    disable_thinking_kwarg: get_env("EMBER_DISABLE_THINKING_KWARG").as_deref()
                        == Some("1"),
                    response_format_fallback: true,
                    zero_cost: true,
                    max_tokens: 256,
                    timeout_secs: 20,
                    debounce_ms,
                })
            }
            ProviderKind::OpenAiCompat => {
                let endpoint = url_override
                    .map(|u| normalize_chat_completions_url(&u))
                    .unwrap_or_else(|| "https://api.openai.com/v1/chat/completions".to_string());
                let api_key = explicit_key
                    .or_else(|| get_env("OPENAI_API_KEY"))
                    .or_else(|| get_env("MODEL_API_KEY"))
                    .or_else(|| get_env("HF_TOKEN"));
                let auth_optional = is_local_url(&endpoint);
                let model = model_override.unwrap_or_else(|| "gpt-4o-mini".to_string());
                let disable_thinking_kwarg = is_local_url(&endpoint)
                    && get_env("EMBER_ENABLE_THINKING").as_deref() != Some("1");

                Ok(Self {
                    provider,
                    endpoint,
                    api_key,
                    auth_optional,
                    model,
                    auto_discover_local_model: false,
                    instruction_role: "system",
                    reasoning_effort: get_env("EMBER_REASONING_EFFORT"),
                    disable_thinking_kwarg,
                    response_format_fallback: true,
                    zero_cost: true,
                    max_tokens: 256,
                    timeout_secs: 20,
                    debounce_ms,
                })
            }
        }
    }

    pub async fn discover_model_if_needed(&mut self) -> Option<String> {
        if !self.auto_discover_local_model {
            return None;
        }
        let models_url = self
            .endpoint
            .strip_suffix("/chat/completions")
            .map(|base| format!("{base}/models"))?;

        let client = Client::builder()
            .timeout(Duration::from_millis(800))
            .build()
            .ok()?;
        let mut req = client.get(models_url);
        if let Some(key) = self.api_key.as_deref() {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json_val: Value = resp.json().await.ok()?;
        let discovered = json_val
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("id"))
            .and_then(|id| id.as_str())
            .or_else(|| {
                json_val
                    .get("models")
                    .and_then(|m| m.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|item| item.get("model"))
                    .and_then(|id| id.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())?;

        self.model = discovered.to_string();
        Some(self.model.clone())
    }
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: [ChatMessage<'a>; 2],
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<Value>,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Usage,
    #[serde(default)]
    timings: Option<LlamaTimings>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponseMessage {
    content: Option<String>,
}

#[derive(Deserialize, Default)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize, Default)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

#[derive(Deserialize, Default)]
struct LlamaTimings {
    #[serde(default)]
    cache_n: u64,
}

#[derive(Clone)]
pub struct OpenAiCompatSynthesizer {
    http: Client,
    cfg: Arc<BackendConfig>,
    static_prefix: Arc<String>,
    schema_format: Arc<Value>,
}

impl OpenAiCompatSynthesizer {
    pub fn new(cfg: BackendConfig, static_prefix: String) -> Result<Self> {
        let http = Client::builder()
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()?;

        Ok(Self {
            http,
            cfg: Arc::new(cfg),
            static_prefix: Arc::new(static_prefix),
            schema_format: Arc::new(ghost_response_format()),
        })
    }

    pub fn model_name(&self) -> &str {
        &self.cfg.model
    }

    pub fn provider_kind(&self) -> ProviderKind {
        self.cfg.provider
    }

    pub fn is_configured(&self) -> bool {
        self.cfg.auth_optional || self.cfg.api_key.is_some()
    }

    pub fn debounce_duration(&self) -> Duration {
        Duration::from_millis(self.cfg.debounce_ms)
    }

    pub fn max_tokens_for_assist(&self) -> u32 {
        self.cfg.max_tokens.max(512)
    }

    async fn send_completion(
        &self,
        instruction: &str,
        user_turn: &str,
        max_tokens: u32,
        response_format: Option<Value>,
        cancel: &CancellationToken,
    ) -> Result<(reqwest::StatusCode, Vec<u8>, u64)> {
        let chat_template_kwargs = self
            .cfg
            .disable_thinking_kwarg
            .then(|| json!({ "enable_thinking": false }));

        let body = ChatCompletionRequest {
            model: &self.cfg.model,
            messages: [
                ChatMessage {
                    role: self.cfg.instruction_role,
                    content: instruction,
                },
                ChatMessage {
                    role: "user",
                    content: user_turn,
                },
            ],
            max_tokens,
            reasoning_effort: self.cfg.reasoning_effort.as_deref(),
            response_format,
            chat_template_kwargs,
        };

        let started = Instant::now();
        let mut req = self.http.post(&self.cfg.endpoint).json(&body);
        if let Some(api_key) = self.cfg.api_key.as_deref() {
            req = req.bearer_auth(api_key);
        }
        let req_fut = req.send();

        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            res = req_fut => res.context("HTTP request failed")?,
        };

        let status = resp.status();
        let raw_bytes = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            bytes = resp.bytes() => bytes.context("Failed reading response body")?,
        };
        let latency_ms = started.elapsed().as_millis() as u64;

        Ok((status, raw_bytes.to_vec(), latency_ms))
    }

    pub async fn complete_json(
        &self,
        instruction: &str,
        user_turn: &str,
        schema: Value,
        max_tokens_override: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<(String, CallSample)> {
        if !self.is_configured() {
            let hint = match self.cfg.provider {
                ProviderKind::MetaMuse => {
                    "Offline mode: export MODEL_API_KEY to enable muse-ember-1.0 synthesis"
                }
                ProviderKind::HuggingFace => {
                    "Offline mode: export HF_TOKEN (or pass --api-key) for Hugging Face Router"
                }
                ProviderKind::Local | ProviderKind::OpenAiCompat => {
                    "Offline mode: export EMBER_API_KEY (or pass --api-key) to enable synthesis"
                }
            };
            bail!("{hint}");
        }

        let max_tokens = max_tokens_override.unwrap_or(self.cfg.max_tokens);
        let approx_tokens = (instruction.len() + user_turn.len()) / 3;
        let safe_limit = max_safe_prompt_tokens_est(self.cfg.provider);
        if approx_tokens > safe_limit {
            bail!(
                "Context guardrail tripped (~{} est tokens exceeds {} limit)",
                approx_tokens,
                safe_limit
            );
        }

        let (mut status, mut raw_bytes, mut latency_ms) = self
            .send_completion(instruction, user_turn, max_tokens, Some(schema), cancel)
            .await?;

        if !status.is_success()
            && self.cfg.response_format_fallback
            && matches!(status.as_u16(), 400 | 422)
            && !cancel.is_cancelled()
        {
            (status, raw_bytes, latency_ms) = self
                .send_completion(instruction, user_turn, max_tokens, None, cancel)
                .await?;
        }

        if !status.is_success() {
            let err_text = String::from_utf8_lossy(&raw_bytes);
            bail!("API {} — {}", status.as_u16(), truncate_err(&err_text, 140));
        }

        let parsed: ChatCompletionResponse =
            serde_json::from_slice(&raw_bytes).context("Invalid API response JSON")?;

        let first_choice = parsed
            .choices
            .first()
            .ok_or_else(|| anyhow!("Empty choices array in API response"))?;
        let finish_reason = first_choice.finish_reason.as_deref();
        let content = first_choice
            .message
            .content
            .as_deref()
            .ok_or_else(|| anyhow!("Empty choices[0].message.content"))?;

        if finish_reason == Some("length") {
            bail!(
                "Truncated response (finish_reason=length, max_tokens={})",
                max_tokens
            );
        }

        let prompt_tokens = parsed.usage.prompt_tokens;
        let mut cached_tokens = parsed
            .usage
            .prompt_tokens_details
            .map(|d| d.cached_tokens)
            .unwrap_or(0);
        if cached_tokens == 0 {
            cached_tokens = parsed.timings.map(|t| t.cache_n).unwrap_or(0);
        }
        let completion_tokens = parsed.usage.completion_tokens;
        let reasoning_tokens = parsed
            .usage
            .completion_tokens_details
            .map(|d| d.reasoning_tokens)
            .unwrap_or(0);

        let cost_usd = if self.cfg.zero_cost {
            0.0
        } else {
            compute_call_cost_usd(prompt_tokens, cached_tokens, completion_tokens)
        };

        let sample = CallSample {
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            reasoning_tokens,
            latency_ms,
            cost_usd,
        };

        Ok((content.to_string(), sample))
    }

    pub async fn predict(
        &self,
        user_turn: &str,
        cancel: &CancellationToken,
    ) -> Result<(GhostPrediction, CallSample)> {
        let (content, sample) = self
            .complete_json(
                &self.static_prefix,
                user_turn,
                (*self.schema_format).clone(),
                None,
                cancel,
            )
            .await?;

        let mut prediction =
            parse_prediction_json(&content).context("Invalid GhostPrediction JSON")?;
        crate::safety::apply_local_risk_guard(&mut prediction);

        Ok((prediction, sample))
    }
}

#[derive(Debug, Clone)]
pub struct DebounceJob {
    pub seq: u64,
    pub immediate: bool,
    pub cwd: PathBuf,
    pub git_branch: Option<String>,
    pub scout_cfg: crate::context::DirScoutConfig,
    pub tool_docs: Vec<crate::tools::ToolDoc>,
    pub history: RollingHistory,
    pub intent: String,
}

#[derive(Debug)]
pub enum SynthEvent {
    Started { seq: u64 },
    DebouncedSkip,
    AbortedInFlight { budget: PersistedBudget },
    BudgetUpdated { budget: PersistedBudget, sample: CallSample },
    CircuitTripped { message: String },
    Ready {
        seq: u64,
        prediction: GhostPrediction,
        sample: CallSample,
        budget: PersistedBudget,
    },
    Error {
        seq: u64,
        message: String,
    },
}

pub fn spawn_debounce_worker(
    synthesizer: OpenAiCompatSynthesizer,
    budget_ledger: BudgetLedger,
    mut job_rx: watch::Receiver<Option<DebounceJob>>,
    event_tx: mpsc::UnboundedSender<SynthEvent>,
) {
    tokio::spawn(async move {
        let mut active_cancel: Option<CancellationToken> = None;

        while job_rx.changed().await.is_ok() {
            if let Some(prev) = active_cancel.take() {
                prev.cancel();
            }

            let maybe_job = job_rx.borrow_and_update().clone();
            let Some(job) = maybe_job else {
                continue;
            };

            let cancel = CancellationToken::new();
            active_cancel = Some(cancel.clone());

            let synth = synthesizer.clone();
            let ledger = budget_ledger.clone();
            let tx = event_tx.clone();
            let err_tx = event_tx.clone();
            let worker_seq = job.seq;
            let debounce = if job.immediate {
                Duration::ZERO
            } else {
                synth.debounce_duration()
            };

            tokio::spawn(async move {
                let res = std::panic::AssertUnwindSafe(async move {
                    if !debounce.is_zero() {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = tx.send(SynthEvent::DebouncedSkip);
                                return;
                            }
                            _ = tokio::time::sleep(debounce) => {}
                        }
                    }

                    if let Err(err) = ledger.check_allowance() {
                        let _ = tx.send(SynthEvent::CircuitTripped {
                            message: err.to_string(),
                        });
                        return;
                    }

                    let _ = tx.send(SynthEvent::Started { seq: job.seq });

                    let radar = crate::context::gather_context_with_config(
                        &job.cwd,
                        &job.intent,
                        job.scout_cfg,
                    )
                    .await;
                    let user_turn = build_dynamic_user_turn_full(
                        &job.cwd,
                        job.git_branch.as_deref(),
                        &radar.files_entries,
                        radar.project_summary.as_deref(),
                        radar.sys_probes.as_deref(),
                        radar.dir_scout.as_deref(),
                        radar.home_scout.as_deref(),
                        radar.dir_matches.as_deref(),
                        &job.tool_docs,
                        &job.history,
                        &job.intent,
                    );

                    match synth.predict(&user_turn, &cancel).await {
                        Ok((prediction, sample)) => {
                            match ledger.record_sample(
                                sample,
                                synth.model_name(),
                                &job.intent,
                                &prediction.cmd,
                            ) {
                                Ok(snapshot) => {
                                    if ledger.is_hackathon_mode()
                                        && snapshot.would_exceed(ledger.hard_cap_usd())
                                    {
                                        let _ = tx.send(SynthEvent::CircuitTripped {
                                            message: format!(
                                                "Budget cap reached (${:.5} / ${:.2})",
                                                snapshot.effective_spend_usd(),
                                                ledger.hard_cap_usd()
                                            ),
                                        });
                                    }
                                    if !cancel.is_cancelled() {
                                        let _ = tx.send(SynthEvent::Ready {
                                            seq: job.seq,
                                            prediction,
                                            sample,
                                            budget: snapshot,
                                        });
                                    } else {
                                        let _ = tx.send(SynthEvent::BudgetUpdated {
                                            budget: snapshot,
                                            sample,
                                        });
                                    }
                                }
                                Err(err) => {
                                    let _ = tx.send(SynthEvent::CircuitTripped {
                                        message: err.to_string(),
                                    });
                                }
                            }
                        }
                        Err(_) if cancel.is_cancelled() => match ledger.record_aborted_inflight()
                        {
                            Ok(snapshot) => {
                                let _ = tx.send(SynthEvent::AbortedInFlight { budget: snapshot });
                            }
                            Err(err) => {
                                let _ = tx.send(SynthEvent::CircuitTripped {
                                    message: err.to_string(),
                                });
                            }
                        },
                        Err(err) => {
                            let _ = tx.send(SynthEvent::Error {
                                seq: job.seq,
                                message: err.to_string(),
                            });
                        }
                    }
                })
                .catch_unwind()
                .await;

                if res.is_err() {
                    let _ = err_tx.send(SynthEvent::Error {
                        seq: worker_seq,
                        message: "internal synthesis worker error (recovered)".to_string(),
                    });
                }
            });
        }
    });
}

pub fn parse_prediction_json(raw: &str) -> Result<GhostPrediction> {
    let trimmed = raw
        .trim()
        .strip_prefix("```json")
        .or_else(|| raw.trim().strip_prefix("```"))
        .unwrap_or(raw.trim())
        .trim_end_matches("```")
        .trim();

    let mut pred: GhostPrediction =
        serde_json::from_str(trimmed).context("Failed to parse GhostPrediction JSON")?;
    pred.cmd = pred.cmd.trim().to_string();
    pred.why = pred.why.trim().to_string();
    Ok(pred)
}

fn truncate_err(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}...", flat.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::RiskLevel;
    use std::collections::HashMap;

    #[test]
    fn parses_compact_and_fenced_predictions() {
        let compact = r#"{"c":"ss -tulnp","r":"s","w":"list open sockets"}"#;
        let pred = parse_prediction_json(compact).unwrap();
        assert_eq!(pred.cmd, "ss -tulnp");
        assert_eq!(pred.risk, RiskLevel::Safe);

        let fenced = "```json\n{\"cmd\":\"rm -rf ./target\",\"risk\":\"destructive\",\"why\":\"clean target\"}\n```";
        let pred2 = parse_prediction_json(fenced).unwrap();
        assert_eq!(pred2.risk, RiskLevel::Destructive);
    }

    #[test]
    fn serializes_meta_muse_compliant_request_body() {
        let cfg = BackendConfig::meta_muse_from_env();
        let req = ChatCompletionRequest {
            model: &cfg.model,
            messages: [
                ChatMessage {
                    role: cfg.instruction_role,
                    content: "STATIC PREFIX",
                },
                ChatMessage {
                    role: "user",
                    content: "[INTENT] show open ports",
                },
            ],
            max_tokens: cfg.max_tokens,
            reasoning_effort: cfg.reasoning_effort.as_deref(),
            response_format: Some(ghost_response_format()),
            chat_template_kwargs: cfg
                .disable_thinking_kwarg
                .then(|| json!({ "enable_thinking": false })),
        };

        let val = serde_json::to_value(&req).unwrap();
        assert_eq!(val["model"], "muse-ember-1.0");
        assert_eq!(val["reasoning_effort"], "minimal");
        assert_eq!(val["messages"][0]["role"], "developer");
        assert_eq!(val["messages"][1]["role"], "user");
        assert!(val.get("chat_template_kwargs").is_none());
        assert!(val.get("stop").is_none());
        assert!(val.get("logit_bias").is_none());
        assert!(val.get("logprobs").is_none());
    }

    #[test]
    fn resolves_local_hf_and_custom_configs_cleanly() {
        let empty_env = |_: &str| None;

        let local = BackendConfig::resolve_with(
            &CliOverrides {
                provider: Some("local".into()),
                ..Default::default()
            },
            empty_env,
            None,
            None,
        )
        .unwrap();
        assert_eq!(local.provider, ProviderKind::Local);
        assert_eq!(local.endpoint, "http://127.0.0.1:8015/v1/chat/completions");
        assert!(local.auth_optional);
        assert!(local.disable_thinking_kwarg);
        assert!(local.zero_cost);
        assert_eq!(local.instruction_role, "system");
        assert!(local.auto_discover_local_model);

        let mut env_map = HashMap::new();
        env_map.insert("HF_TOKEN", "hf_test_token");
        let hf = BackendConfig::resolve_with(
            &CliOverrides {
                provider: Some("hf".into()),
                model: Some("Qwen/Qwen2.5-Coder-1.5B-Instruct".into()),
                ..Default::default()
            },
            |k| env_map.get(k).map(|v| (*v).to_string()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(hf.provider, ProviderKind::HuggingFace);
        assert_eq!(hf.endpoint, "https://router.huggingface.co/v1/chat/completions");
        assert_eq!(hf.api_key.as_deref(), Some("hf_test_token"));
        assert_eq!(hf.model, "Qwen/Qwen2.5-Coder-1.5B-Instruct");
        assert!(!hf.auth_optional);

        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:8015"),
            "http://127.0.0.1:8015/v1/chat/completions"
        );
        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:8015/v1/"),
            "http://127.0.0.1:8015/v1/chat/completions"
        );
        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:8015/v1/chat/completions"),
            "http://127.0.0.1:8015/v1/chat/completions"
        );

        let meta_err = BackendConfig::resolve_with(
            &CliOverrides {
                provider: Some("meta".into()),
                model: Some("other".into()),
                ..Default::default()
            },
            empty_env,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(meta_err.contains("muse-ember-1.0"));
    }

    #[test]
    fn meta_key_file_fallback_and_env_override() {
        let from_file = BackendConfig::resolve_with(
            &CliOverrides::default(),
            |_| None,
            None,
            Some("file_key_123".to_string()),
        )
        .unwrap();
        assert_eq!(from_file.provider, ProviderKind::MetaMuse);
        assert_eq!(from_file.api_key.as_deref(), Some("file_key_123"));
        assert_eq!(from_file.max_tokens, 1024);
        assert_eq!(from_file.debounce_ms, 550);

        let from_env = BackendConfig::resolve_with(
            &CliOverrides::default(),
            |k| match k {
                "MODEL_API_KEY" => Some("env_key_456".to_string()),
                "EMBER_DEBOUNCE_MS" => Some("800".to_string()),
                _ => None,
            },
            None,
            Some("file_key_123".to_string()),
        )
        .unwrap();
        assert_eq!(from_env.api_key.as_deref(), Some("env_key_456"));
        assert_eq!(from_env.debounce_ms, 800);

        let low_clamp = BackendConfig::resolve_with(
            &CliOverrides::default(),
            |k| (k == "EMBER_DEBOUNCE_MS").then(|| "50".to_string()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(low_clamp.debounce_ms, 150);

        let high_clamp = BackendConfig::resolve_with(
            &CliOverrides::default(),
            |k| (k == "EMBER_DEBOUNCE_MS").then(|| "9999".to_string()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(high_clamp.debounce_ms, 3000);
    }

    #[tokio::test]
    async fn provider_context_guardrail_respects_200k_cliff_and_local_cap() {
        assert_eq!(max_safe_prompt_tokens_est(ProviderKind::MetaMuse), 185_000);
        assert_eq!(max_safe_prompt_tokens_est(ProviderKind::HuggingFace), 48_000);
        assert_eq!(max_safe_prompt_tokens_est(ProviderKind::Local), 24_000);

        let local_cfg = BackendConfig {
            provider: ProviderKind::Local,
            endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
            api_key: None,
            auth_optional: true,
            model: "local-test".into(),
            auto_discover_local_model: false,
            instruction_role: "system",
            reasoning_effort: None,
            disable_thinking_kwarg: false,
            response_format_fallback: true,
            zero_cost: true,
            max_tokens: 128,
            timeout_secs: 1,
            debounce_ms: 550,
        };
        let local_synth = OpenAiCompatSynthesizer::new(local_cfg, "SYS".into()).unwrap();
        let cancel = CancellationToken::new();
        // ~25,000 est tokens (> 24,000 Local limit) must trip before HTTP.
        let over_local = "x".repeat(75_003);
        let err_local = local_synth
            .complete_json("SYS", &over_local, ghost_response_format(), None, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err_local.contains("Context guardrail tripped"), "got: {err_local}");
        assert!(err_local.contains("24000"), "got: {err_local}");

        let meta_cfg = BackendConfig {
            provider: ProviderKind::MetaMuse,
            endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
            api_key: Some("fake-key".into()),
            auth_optional: false,
            model: "muse-ember-1.0".into(),
            auto_discover_local_model: false,
            instruction_role: "developer",
            reasoning_effort: Some("minimal".into()),
            disable_thinking_kwarg: false,
            response_format_fallback: false,
            zero_cost: false,
            max_tokens: 256,
            timeout_secs: 1,
            debounce_ms: 550,
        };
        let meta_synth = OpenAiCompatSynthesizer::new(meta_cfg, "SYS".into()).unwrap();

        // ~100,000 est tokens (< 185,000 MetaMuse limit) must NOT trip the guardrail (fails on dead port instead).
        let ok_meta = "x".repeat(300_000);
        let err_ok = meta_synth
            .complete_json("SYS", &ok_meta, ghost_response_format(), None, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(!err_ok.contains("Context guardrail tripped"), "got: {err_ok}");

        // ~186,000 est tokens (> 185,000 MetaMuse limit) MUST trip the guardrail.
        let over_meta = "x".repeat(560_000);
        let err_over = meta_synth
            .complete_json("SYS", &over_meta, ghost_response_format(), None, &cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(err_over.contains("Context guardrail tripped"), "got: {err_over}");
        assert!(err_over.contains("185000"), "got: {err_over}");
    }
}
