// genai 适配器：把项目自有的 ChatClient / VisionClient 角色抽象，桥到 genai crate
// 的统一多厂商 chat 接口（DeepSeek / Aliyun(Qwen) / OpenAI / Anthropic / Ollama…）。
//
// 定位（见 docs/model-abstraction.md）：
//   - T1「配置驱动」的默认实现底座。用户只填 ModelConfig（provider/model/key/base_url），
//     一套代码通吃多厂商，无需实现接口。
//   - trait 抽象层（llm.rs 的 ChatClient/VisionClient）不动，仍是 T2 逃生口与测试 mock。
//
// 确定性约定与 llm.rs 的裸 API 客户端对齐：文本 temperature 0 + tool_choice required
//（DeepSeek 另加 thinking disabled）；视觉 temperature 0 + top_k 1（贪婪解码）。
// 私有旋钮（thinking / top_k）经 genai 的 ChatOptions.extra_body 透传。
//
// ⚠️ Qwen `-max` 坑：genai 把以 -max/-high/-low/-min(imal)/-xhigh/-zero/-none 结尾的模型名
// 当「推理强度后缀」剥离并注入 reasoning_effort，导致 DashScope 404/400。对 Qwen 类模型
// 用 extra_body 强制覆盖 model + reasoning_effort:none 抹平（x_merge 浅层覆盖）。

use crate::llm::{
    AssistantMessage, ChatClient, ChatResult, LlmError, Message, SplitTableVerdict,
    TableTranscription, ToolCall, ToolCallFunction, Usage, VisionClient,
};
use async_trait::async_trait;
use genai::Client;
use genai::ServiceTarget;
use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage, ChatOptions, ChatRequest, ContentPart, MessageContent, Tool, ToolChoice,
    ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{ModelIden, ModelName};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

// ── 配置模型（T1）：三端以 JSON 原生形状传入 ──

/// 单角色的模型接入配置（文本裁决 or 视觉裁决各一份）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderConfig {
    /// 厂商/协议标识：deepseek / aliyun(qwen,dashscope) / openai / anthropic / gemini /
    /// ollama / groq / xai。省略时从 `model` 名推断（genai AdapterKind::from_model）。
    /// 通过自定义 `base_url` 反向代理转发至 DashScope 兼容端点（含自定义模型别名）时，
    /// 视觉角色会自动保留 `top_k=1`；若实际后端为严格 OpenAI 协议并拒收 `top_k`，会在首次 400/422 后自动回落。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 模型名（如 deepseek-chat、qwen-vl-max、gpt-4o、claude-3-5-sonnet…）。
    pub model: String,
    /// API key。省略时回落到该厂商在 genai 里的默认环境变量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// OpenAI 兼容端点 base_url（私有化部署/自定义网关）。省略时用该厂商默认端点。
    /// 同时兼容 camelCase `baseUrl` 与 Python 习惯的 snake_case `base_url`。
    #[serde(default, alias = "base_url", skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

/// 换模型的整体配置：文本裁决 + 视觉裁决各自独立。任一为 None 时该角色回落 env 默认。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelConfig {
    /// 文本推理角色（DeepSeek 占坑位）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ProviderConfig>,
    /// 视觉裁决角色（Qwen-VL 占坑位）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<ProviderConfig>,
}

impl ProviderConfig {
    /// 校验配置合法性（模型非空、provider 可解析、端点 URL 与凭证方案无冲突）。
    /// 供 `refine()` 在查缓存前早检，确保冷/热缓存对非法配置行为完全一致。
    /// 校验配置结构（未知厂商、空模型名、非法 URL、Basic Auth userinfo 与显式 key 冲突等）。
    pub fn validate(&self) -> Result<(), LlmError> {
        validate_provider_config(self).map(|_| ())
    }

    /// 返回用于缓存身份的端点指纹：优先显式 `base_url`；省略时若为 `genai_N::` 命名空间，
    /// 则对当前 `GENAI_N_ENDPOINT` 环境变量取指纹，确保长生命周期进程切换环境变量端点时隔离缓存。
    fn effective_endpoint_fingerprint(&self) -> Option<String> {
        if let Some(raw) = self.base_url.as_deref() {
            return Some(endpoint_fingerprint(raw));
        }
        if let Ok(AdapterKind::Custom(n)) = resolve_adapter(self) {
            let env_name = format!("GENAI_{n}_ENDPOINT");
            if let Ok(raw) = std::env::var(&env_name)
                && !raw.trim().is_empty()
            {
                return Some(endpoint_fingerprint(&raw));
            }
        }
        None
    }

    /// 稳定的「模型身份」字段元组（进缓存 key）：换模型或换自定义端点必须命中不同缓存。
    /// `base_url`（或 `GENAI_N_ENDPOINT`）仅以单向 SHA-256 指纹进入身份，绝不把 URL 中的凭证
    /// （如 userinfo 或 Azure `?code=`）暴露到公开缓存 key 或日志里。
    /// 只要显式传了 `base_url`（哪怕是全空白的非法值），都与省略 `base_url`（`None`）产生不同缓存身份，
    /// 避免热缓存下非法空白 `base_url` 误命中默认端点的缓存而跳过校验。
    fn identity_tuple(&self) -> (Option<&str>, &str, Option<String>) {
        (
            self.provider.as_deref(),
            self.model.as_str(),
            self.effective_endpoint_fingerprint(),
        )
    }
}

/// 将 `base_url` 经路径感知归一化后，用 `ring::digest::SHA256` 转为 16 位十六进制单向指纹：
/// - 保留 userinfo / query 进哈希输入，使按 Basic Auth 或 query 路由不同后端的端点命中不同缓存；
/// - 哈希单向不可逆，绝不把 URL 中的凭证（含 `?code=` / userinfo / 非法 URL 原文）暴露到缓存 key。
fn endpoint_fingerprint(raw: &str) -> String {
    let canonical = normalize_base_url(raw);
    let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest.as_ref()[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

impl ModelConfig {
    /// 缓存 key 用的模型身份：文本 + 视觉都进（两者都影响清洗产物）。
    /// 用结构化 JSON 数组独立编码 `(provider, model, endpoint_fingerprint)`，
    /// 彻底杜绝模型名含 `::` / `|` / `@ep:` 等分隔符造成的缓存 key 碰撞。
    pub fn cache_identity(&self) -> String {
        let r = self.reasoning.as_ref().map(ProviderConfig::identity_tuple);
        let v = self.vision.as_ref().map(ProviderConfig::identity_tuple);
        serde_json::to_string(&(r, v)).unwrap_or_default()
    }
}

// ── provider → genai AdapterKind ──

fn resolve_adapter(cfg: &ProviderConfig) -> Result<AdapterKind, LlmError> {
    match cfg.provider.as_deref() {
        Some(p) => Ok(match p.to_ascii_lowercase().as_str() {
            "deepseek" => AdapterKind::DeepSeek,
            "aliyun" | "qwen" | "dashscope" => AdapterKind::Aliyun,
            "openai" | "openai-compatible" | "custom" => AdapterKind::OpenAI,
            "anthropic" | "claude" => AdapterKind::Anthropic,
            "gemini" | "google" => AdapterKind::Gemini,
            "ollama" => AdapterKind::Ollama,
            "groq" => AdapterKind::Groq,
            "xai" | "grok" => AdapterKind::Xai,
            other => {
                return Err(LlmError(format!(
                    "未知 provider「{other}」——支持 deepseek/aliyun/openai/anthropic/gemini/ollama/groq/xai，\
                     或省略 provider 由 model 名推断"
                )));
            }
        }),
        None => AdapterKind::from_model(&cfg.model).map_err(|e| {
            LlmError(format!(
                "无法从 model 名「{}」推断 provider，请显式指定 provider: {e}",
                cfg.model
            ))
        }),
    }
}

/// base_url 路径感知归一化：genai 用 `base_url.join("chat/completions")` 拼路径，
/// 路径段末尾必须带 `/`（否则最后一段会被替换掉）。同时剥离 `#fragment`；带 query 参数时把 `/` 补在 path 上而非 query 末尾，
/// 确保请求路由与缓存指纹完全一致。
fn normalize_base_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        parsed.set_fragment(None);
        if !parsed.path().ends_with('/') {
            let p = format!("{}/", parsed.path());
            parsed.set_path(&p);
        }
        return parsed.to_string();
    }
    if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    }
}

/// 走 OpenAI `/chat/completions` JSON 协议的适配器白名单：
/// 这些适配器均按 `Url::join("chat/completions")` 拼路径（保留 query），
/// 且当端点携带 URL 凭证（`userinfo` 或 `?query`）时直接经 `reqwest` 发起请求，
/// 从源头绕开 `genai::webc` 对裸响应体的 `tracing::trace!`（涵盖 tracing subscriber 与 `tracing/log` 桥接路径）。
fn is_openai_chat_completions_adapter(kind: AdapterKind) -> bool {
    matches!(
        kind,
        AdapterKind::OpenAI
            | AdapterKind::Fireworks
            | AdapterKind::Together
            | AdapterKind::Groq
            | AdapterKind::Aihubmix
            | AdapterKind::Kimi
            | AdapterKind::Mimo
            | AdapterKind::Moonshot
            | AdapterKind::Nebius
            | AdapterKind::Xai
            | AdapterKind::DeepSeek
            | AdapterKind::BigModel
            | AdapterKind::Aliyun
            | AdapterKind::Omlx
            | AdapterKind::GithubCopilot
            | AdapterKind::OpenRouter
            | AdapterKind::AtlasCloud
            | AdapterKind::Custom(_)
    )
}

/// 支持在 `base_url` 中保留 `?query` 参数的适配器（OpenAI `/chat/completions` 族 + `OpenAIResp` `/responses`）。
/// Anthropic / Gemini / Ollama 等原生适配器做直接字符串拼接，带 query 会拼坏路径。
fn supports_base_url_query(kind: AdapterKind) -> bool {
    kind == AdapterKind::OpenAIResp || is_openai_chat_completions_adapter(kind)
}

fn openai_endpoint_url(base_url: &str, suffix: &str) -> Result<reqwest::Url, LlmError> {
    let canonical = normalize_base_url(base_url);
    let parsed =
        reqwest::Url::parse(&canonical).map_err(|e| LlmError(format!("base_url 解析失败: {e}")))?;
    let query = parsed.query().map(str::to_owned);
    let mut full = parsed
        .join(suffix)
        .map_err(|e| LlmError(format!("拼接 {suffix} 路径失败: {e}")))?;
    full.set_query(query.as_deref());
    Ok(full)
}

fn openai_chat_completions_url(base_url: &str) -> Result<reqwest::Url, LlmError> {
    openai_endpoint_url(base_url, "chat/completions")
}

fn openai_responses_url(base_url: &str) -> Result<reqwest::Url, LlmError> {
    openai_endpoint_url(base_url, "responses")
}

struct BuiltClient {
    client: Client,
    /// 与 `genai::Client` 共享同一连接池的 `reqwest::Client`，供直连通道复用连接。
    http: reqwest::Client,
    model: ModelIden,
    kind: AdapterKind,
    /// 调用方是否显式传入了 `ProviderConfig.base_url`（显式端点优先级高于 `GENAI_{n}_ENDPOINT` 环境变量）。
    has_explicit_base_url: bool,
    /// 调用方是否显式传入了 `ProviderConfig.key`（用于动态解析 `GENAI_{n}_ENDPOINT` 时检测 userinfo+key 冲突）。
    has_explicit_key: bool,
    /// 生效的端点 URL（显式 `cfg.base_url` 或构造期检测到的 `GENAI_{n}_ENDPOINT` 归一化结果，用于 `supports_top_k`）。
    effective_base_url: Option<String>,
    /// 显式 `cfg.base_url` 携带 userinfo 或 `?query`（如 `?code=`）时的完整直连 URL，
    /// 彻底绕开 `genai::webc` 的裸响应体 `tracing::trace!`，并屏蔽所有错误响应体回显。
    /// 注意：环境变量 `GENAI_{n}_ENDPOINT` 不在此处钉死，而是按次与 `GENAI_{n}_API_KEY` 同步解析以支持热轮换。
    direct_openai_url: Option<reqwest::Url>,
    redact_error_body: bool,
}

#[derive(Clone, Copy, Default)]
struct EndpointCredFlags {
    has_query: bool,
    has_userinfo: bool,
}

impl EndpointCredFlags {
    fn has_any(self) -> bool {
        self.has_query || self.has_userinfo
    }
}

fn validate_endpoint_url(
    raw: &str,
    label: &str,
    kind: AdapterKind,
) -> Result<(String, EndpointCredFlags), LlmError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError(format!("{label} 不能为空")));
    }
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|e| LlmError(format!("{label} 不是合法 URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(LlmError(format!("{label} 必须是带主机的 http/https URL")));
    }
    let flags = EndpointCredFlags {
        has_query: parsed.query().is_some(),
        has_userinfo: !parsed.username().is_empty() || parsed.password().is_some(),
    };
    // Anthropic / Gemini / Ollama 等原生适配器直接拼路径，不支持带 query 的 base_url；
    // OpenAI / OpenAIResp 等均支持 query（带 URL 凭证时统一走直连 reqwest 通道，分别直连 `/chat/completions` 或 `/responses`）；
    // 仅含 userinfo（Basic Auth）而不含 query 时允许原生适配器继续走各自协议（reqwest 自动剥离 userinfo 并转为 Basic 头）。
    if flags.has_query && !supports_base_url_query(kind) {
        return Err(LlmError(format!(
            "{label} 对 {kind} 适配器不支持携带 query 参数"
        )));
    }
    Ok((normalize_base_url(trimmed), flags))
}

struct ValidatedProvider {
    kind: AdapterKind,
    has_explicit_base_url: bool,
    has_explicit_key: bool,
    explicit_base_url: Option<String>,
    effective_base_url: Option<String>,
    direct_openai_url: Option<reqwest::Url>,
    redact_error_body: bool,
}

fn validate_provider_config(cfg: &ProviderConfig) -> Result<ValidatedProvider, LlmError> {
    if cfg.model.trim().is_empty() {
        return Err(LlmError("ProviderConfig.model 不能为空".into()));
    }
    let kind = resolve_adapter(cfg)?;
    let has_explicit_base_url = cfg.base_url.is_some();
    let has_explicit_key = cfg.key.is_some();
    let (explicit_base_url, effective_base_url, flags) = match cfg.base_url.as_deref() {
        Some(raw) => {
            let (norm, flags) = validate_endpoint_url(raw, "ProviderConfig.base_url", kind)?;
            (Some(norm.clone()), Some(norm), flags)
        }
        None => match kind {
            AdapterKind::Custom(n) => {
                let env_name = format!("GENAI_{n}_ENDPOINT");
                match std::env::var(&env_name) {
                    Ok(raw) if !raw.trim().is_empty() => {
                        let (norm, flags) = validate_endpoint_url(&raw, &env_name, kind)?;
                        (None, Some(norm), flags)
                    }
                    _ => (None, None, EndpointCredFlags::default()),
                }
            }
            _ => (None, None, EndpointCredFlags::default()),
        },
    };
    // Bearer 认证协议簇（OpenAI / OpenAIResp 及兼容网关）里，URL Basic Auth 与 key 共用同一个
    // `Authorization` 请求头，同时传入会造成双头冲突或静默覆盖，构造期明确拒绝。
    // Anthropic（x-api-key）/ Gemini（x-goog-api-key）等使用独立凭证头，允许与 URL Basic Auth 并存。
    if flags.has_userinfo && has_explicit_key && supports_base_url_query(kind) {
        return Err(LlmError(
            "ProviderConfig.base_url 包含 Basic Auth userinfo 时不能同时指定 key（两者共用 Authorization 请求头）"
                .into(),
        ));
    }
    // 仅对显式 `cfg.base_url` 钉住直连 URL；`GENAI_{n}_ENDPOINT` 环境变量在每次请求时与 `GENAI_{n}_API_KEY`
    // 同步解析，避免长生命周期复用客户端在网关与密钥轮换后把新密钥发往旧网关。
    let direct_openai_url = if flags.has_any() && supports_base_url_query(kind) {
        explicit_base_url
            .as_deref()
            .map(|norm| {
                if kind == AdapterKind::OpenAIResp {
                    openai_responses_url(norm)
                } else {
                    openai_chat_completions_url(norm)
                }
            })
            .transpose()?
    } else {
        None
    };
    Ok(ValidatedProvider {
        kind,
        has_explicit_base_url,
        has_explicit_key,
        explicit_base_url,
        effective_base_url,
        direct_openai_url,
        redact_error_body: has_explicit_base_url && flags.has_any(),
    })
}

/// 构造一个 genai Client：复用进程自建的 ring-provider reqwest client；用
/// ServiceTargetResolver 注入显式 key / base_url 覆盖（省略则按次从该厂商默认端点/env 同步解析）。
fn build_client(cfg: &ProviderConfig) -> Result<BuiltClient, LlmError> {
    let validated = validate_provider_config(cfg)?;
    let key = cfg.key.clone();

    let http = crate::llm::http_client();
    let explicit_base_for_resolver = validated.explicit_base_url.clone();
    let mut builder = Client::builder().with_reqwest(http.clone());
    builder = builder.with_service_target_resolver_fn(
        move |mut target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
            if let Some(k) = &key {
                target.auth = AuthData::from_single(k.clone());
            }
            if let Some(b) = &explicit_base_for_resolver {
                target.endpoint = Endpoint::from_owned(b.clone());
            }
            Ok(target)
        },
    );

    let model = ModelIden::new(validated.kind, ModelName::from(cfg.model.clone()));
    Ok(BuiltClient {
        client: builder.build(),
        http,
        model,
        kind: validated.kind,
        has_explicit_base_url: validated.has_explicit_base_url,
        has_explicit_key: validated.has_explicit_key,
        effective_base_url: validated.effective_base_url,
        direct_openai_url: validated.direct_openai_url,
        redact_error_body: validated.redact_error_body,
    })
}

/// genai 的推理强度后缀白名单（`ReasoningEffort`/`Verbosity::from_keyword`）：
/// 以 `-<kw>` 结尾的模型名会被剥离并注入 reasoning_effort。
fn ends_with_effort_suffix(model: &str) -> bool {
    matches!(
        model.rsplit_once('-').map(|(_, last)| last),
        Some("zero" | "none" | "low" | "medium" | "high" | "xhigh" | "max" | "minimal")
    )
}

/// 是否需要 Qwen `-max` 绕过：Aliyun/DashScope 系或名字含 qwen，且命中被剥离的后缀。
/// 命中时用 extra_body 覆盖 model（还原被剥的名字）+ reasoning_effort:none（抹掉被误注入的强度）。
fn needs_qwen_effort_fix(kind: AdapterKind, model: &str) -> bool {
    let is_qwen_family = kind == AdapterKind::Aliyun || model.to_ascii_lowercase().contains("qwen");
    is_qwen_family && ends_with_effort_suffix(model)
}

fn qwen_fix_entries(map: &mut Map<String, Value>, model: &str) {
    map.insert("model".into(), Value::String(model.to_string()));
    map.insert("reasoning_effort".into(), json!({ "effort": "none" }));
}

// ── 瞬态重试（对齐 llm.rs 的裸 API 客户端节奏）──

/// 递归沿 `Error::source()`（及 `std::io::Error::get_ref()`）检查是否为永久性 TLS 证书校验失败
/// （如私有网关自签/过期/域名不匹配证书），这类错误重试无法自愈，应立即失败。
fn is_tls_cert_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(tls_err) = e.downcast_ref::<rustls::Error>() {
            return matches!(
                tls_err,
                rustls::Error::InvalidCertificate(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::UnsupportedNameType
                    | rustls::Error::InvalidCertRevocationList(_)
            );
        }
        if let Some(io_err) = e.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_err.get_ref()
            && is_tls_cert_error(inner)
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// 当 `reqwest::Error::is_decode()` 为真时，沿 `source()` 链区分「响应体传输中途断连」与「永久性解码/解压错误」：
/// - `std::io::Error` 仅对明确的网络传输类 `ErrorKind`（`ConnectionReset` / `TimedOut` 等）直接判瞬态，
///   直接排除 gzip/deflate/brotli 损坏流（`InvalidInput` / `InvalidData` 以及缺少尾部校验的裸 `UnexpectedEof`）；
///   `Other` 与 `UnexpectedEof` 仅在其内嵌源错误为传输错误时判瞬态；
/// - `serde_json::Error` 直接判非瞬态；
/// - `hyper` 响应体读中断（如 `connection closed before message completed` / `error reading a body from connection`）判瞬态。
fn is_transient_decode_node(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.downcast_ref::<serde_json::Error>().is_some() {
            return false;
        }
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            return match io_err.kind() {
                std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::NotConnected => true,
                std::io::ErrorKind::Other | std::io::ErrorKind::UnexpectedEof => io_err
                    .get_ref()
                    .is_some_and(|inner| is_transient_decode_node(inner)),
                _ => false,
            };
        }
        let msg = e.to_string().to_ascii_lowercase();
        if msg.contains("connection closed before message completed")
            || msg.contains("error reading a body from connection")
            || msg.contains("connection error")
            || msg.contains("http2 error")
            || msg.contains("channel closed")
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// 按 `genai::Error` 结构化状态码与底层 `reqwest` 传输错误判断是否瞬态：
/// - HTTP 408/429/500/502/503/504 重试；其余 4xx（哪怕响应体含 "Connection denied" 等词）立即失败；
/// - 永久性 TLS 证书校验失败（`rustls::Error::InvalidCertificate` 等）不重试；
/// - `reqwest` 超时 / 连接 / 发包 / 响应体传输中断重试；损坏压缩流（gzip `InvalidData`/`InvalidInput`）、
///   构造/重定向错误与 `genai` 独立的 `ResponseFailedInvalidJson`/`ResponseFailedNotJson` 不重试。
fn is_transient_reqwest_error(req_err: &reqwest::Error) -> bool {
    if is_tls_cert_error(req_err) {
        return false;
    }
    req_err.is_timeout()
        || req_err.is_connect()
        || req_err.is_request()
        || req_err.is_body()
        || (req_err.is_decode()
            && std::error::Error::source(req_err).is_some_and(is_transient_decode_node))
}

fn is_transient_webc(err: &genai::webc::Error) -> bool {
    match err {
        genai::webc::Error::ResponseFailedStatus { status, .. } => {
            crate::llm::retryable_status(status.as_u16())
        }
        genai::webc::Error::Reqwest(req_err) => is_transient_reqwest_error(req_err),
        _ => false,
    }
}

fn is_transient_error(err: &genai::Error) -> bool {
    match err {
        genai::Error::WebAdapterCall { webc_error, .. }
        | genai::Error::WebModelCall { webc_error, .. } => is_transient_webc(webc_error),
        genai::Error::HttpError { status, .. } => crate::llm::retryable_status(status.as_u16()),
        _ => false,
    }
}

/// 剔除 URL 中的 userinfo / query / fragment，避免把网关凭证（如 `?code=` / Basic Auth）写进日志或错误消息。
fn sanitize_url_for_log(url: &reqwest::Url) -> String {
    let mut safe = url.clone();
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.set_query(None);
    safe.set_fragment(None);
    safe.to_string()
}

fn sanitize_reqwest_error(req_err: reqwest::Error) -> String {
    let safe_url = req_err.url().map(sanitize_url_for_log);
    let stripped = req_err.without_url();
    match safe_url {
        Some(u) => format!("{stripped} (url: {u})"),
        None => stripped.to_string(),
    }
}

fn format_webc_error(webc_error: genai::webc::Error, redact_body: bool) -> String {
    match webc_error {
        genai::webc::Error::Reqwest(req_err) => sanitize_reqwest_error(req_err),
        genai::webc::Error::ResponseFailedStatus { status, .. } if redact_body => {
            format!("HTTP {status} (response details redacted)")
        }
        genai::webc::Error::ResponseFailedNotJson { .. } if redact_body => {
            "Response content type is not JSON (response details redacted)".into()
        }
        genai::webc::Error::ResponseFailedInvalidJson { .. } if redact_body => {
            "Response was invalid JSON (response details redacted)".into()
        }
        other => other.to_string(),
    }
}

fn format_genai_error(err: genai::Error, redact_body: bool) -> String {
    match err {
        genai::Error::WebModelCall {
            model_iden,
            webc_error,
        } => {
            let safe = format_webc_error(webc_error, redact_body);
            format!("Web call failed for model '{model_iden}'. Cause: {safe}")
        }
        genai::Error::WebAdapterCall {
            adapter_kind,
            webc_error,
        } => {
            let safe = format_webc_error(webc_error, redact_body);
            format!("Web call failed for adapter '{adapter_kind}'. Cause: {safe}")
        }
        genai::Error::HttpError {
            status,
            canonical_reason,
            ..
        } if redact_body => {
            format!("HTTP error: {status} {canonical_reason} (response details redacted)")
        }
        genai::Error::ChatResponseGeneration { model_iden, .. } if redact_body => {
            format!("Error while generating ChatResponse for '{model_iden}' (details redacted)")
        }
        genai::Error::ChatResponse { model_iden, .. } if redact_body => {
            format!("Error event in stream for model '{model_iden}' (details redacted)")
        }
        genai::Error::StreamParse { model_iden, .. } if redact_body => {
            format!("Failed to parse stream data for model '{model_iden}' (details redacted)")
        }
        genai::Error::InvalidJsonResponseElement { .. } if redact_body => {
            "Invalid JSON response element (details redacted)".into()
        }
        other => other.to_string(),
    }
}

async fn exec_with_retry_raw(
    client: &Client,
    model: &ModelIden,
    req: &ChatRequest,
    opts: &ChatOptions,
) -> Result<genai::chat::ChatResponse, genai::Error> {
    let mut attempt = 1;
    loop {
        if attempt > 1 {
            crate::llm::retry_backoff(attempt, None).await;
        }
        match client
            .exec_chat(model.clone(), req.clone(), Some(opts))
            .await
        {
            Ok(resp) => return Ok(resp),
            Err(e) => {
                if attempt < crate::llm::MAX_ATTEMPTS && is_transient_error(&e) {
                    attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

fn format_exec_error(who: &str, err: genai::Error, redact_body: bool) -> LlmError {
    LlmError(format!(
        "{who} 调用失败: {}",
        format_genai_error(err, redact_body)
    ))
}

async fn exec_with_retry(
    client: &Client,
    model: &ModelIden,
    req: &ChatRequest,
    opts: &ChatOptions,
    who: &str,
    redact_body: bool,
) -> Result<genai::chat::ChatResponse, LlmError> {
    exec_with_retry_raw(client, model, req, opts)
        .await
        .map_err(|e| format_exec_error(who, e, redact_body))
}

// ── 带 URL 凭证端点的直连 OpenAI `/chat/completions` 通道（从源头杜绝 genai::webc 裸响应体日志）──

enum DirectCallError {
    Transport(String),
    HttpStatus {
        status: reqwest::StatusCode,
        top_k_rejected: bool,
    },
    InvalidJson,
}

impl DirectCallError {
    fn is_top_k_rejected(&self) -> bool {
        matches!(
            self,
            Self::HttpStatus {
                top_k_rejected: true,
                ..
            }
        )
    }

    fn into_llm_error(self, who: &str) -> LlmError {
        match self {
            Self::Transport(msg) => LlmError(format!("{who} 调用失败: {msg}")),
            Self::HttpStatus { status, .. } => LlmError(format!(
                "{who} 调用失败: HTTP {status} (response details redacted)"
            )),
            Self::InvalidJson => LlmError(format!(
                "{who} 调用失败: Response was invalid JSON (response details redacted)"
            )),
        }
    }
}

/// 解析直连通道的 Bearer key（对齐 genai 的 `get_api_key` 安全边界）：
/// - 显式传 `key: Some("")` 代表调用方主动选择纯 query 认证（如 `?code=`），省略 `Authorization` 头；
/// - 环境变量 `FromEnv` 缺失或空时**本地立即报错**，绝不把文档文本/图像无认证发往上游；
/// - 仅 `Omlx` 允许 `AuthData::None` 匿名访问（与 genai `OmlxAdapter` 一致）。
fn resolve_direct_bearer(auth: &AuthData, kind: AdapterKind) -> Result<Option<String>, LlmError> {
    match auth {
        AuthData::Key(k) => Ok((!k.is_empty()).then(|| k.clone())),
        AuthData::FromEnv(env_name) => match std::env::var(env_name) {
            Ok(v) if !v.is_empty() => Ok(Some(v)),
            _ => Err(LlmError(format!("缺少 API key 环境变量 {env_name}"))),
        },
        AuthData::None if kind == AdapterKind::Omlx => Ok(None),
        AuthData::None => Err(LlmError(format!("{kind} 适配器缺少 API key"))),
        _ => Err(LlmError(format!(
            "{kind} 适配器使用了直连通道不支持的认证方式"
        ))),
    }
}

/// 直连 OpenAI `/chat/completions` 通道上的模型名与推理强度归一化（与 `genai` 各适配器保持一致）：
/// - 剥离 `ns::` 命名空间前缀；
/// - Fireworks 短模型名不含 `/` 时补全 `accounts/fireworks/models/` 前缀；
/// - 非 Qwen 家族保留 `genai` 的 `-high`/`-low` 等推理强度后缀解析（返回 `(model_name, reasoning_effort_keyword)`）；
/// - Qwen 家族（如 `qwen-vl-max`）保留原始字面模型名、不剥 `-max` 也不注入 `reasoning_effort`。
fn resolve_direct_model_and_effort(model: &ModelIden) -> (String, Option<&'static str>) {
    let (_, raw) = model.model_name.namespace_and_name();
    let expanded = if model.adapter_kind == AdapterKind::Fireworks && !raw.contains('/') {
        format!("accounts/fireworks/models/{raw}")
    } else {
        raw.to_string()
    };
    if needs_qwen_effort_fix(model.adapter_kind, &expanded) {
        return (expanded, None);
    }
    let (effort, trimmed) = genai::chat::ReasoningEffort::from_model_name(&expanded);
    let keyword = effort.and_then(|e| match e {
        genai::chat::ReasoningEffort::Zero => Some("none"),
        genai::chat::ReasoningEffort::Low => Some("low"),
        genai::chat::ReasoningEffort::Medium => Some("medium"),
        genai::chat::ReasoningEffort::High => Some("high"),
        genai::chat::ReasoningEffort::XHigh => Some("xhigh"),
        genai::chat::ReasoningEffort::Max => Some("max"),
        genai::chat::ReasoningEffort::Minimal => Some("minimal"),
        genai::chat::ReasoningEffort::Budget(_) => None,
    });
    (trimmed.to_string(), keyword)
}

fn apply_direct_reasoning_effort(
    body: &mut Value,
    adapter_kind: AdapterKind,
    effort_keyword: Option<&'static str>,
) {
    let Some(kw) = effort_keyword else {
        return;
    };
    body["reasoning_effort"] = json!(kw);
    if adapter_kind == AdapterKind::Omlx {
        body["chat_template_kwargs"] = json!({
            "enable_thinking": true,
            "reasoning_effort": kw,
            "preserve_thinking": false,
        });
    }
}

fn matches_model_family(lower: &str, prefix: &str) -> bool {
    lower == prefix
        || lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.starts_with('-') || rest.starts_with('.') || rest.starts_with('_')
        })
}

/// GPT-5.x 与 o 系列模型在严格 OpenAI `/chat/completions` 端点上要求使用 `max_completion_tokens` 而非 `max_tokens`。
fn is_openai_reasoning_family(model_name: &str) -> bool {
    let lower = model_name.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    matches_model_family(base, "gpt-5")
        || matches_model_family(base, "o1")
        || matches_model_family(base, "o3")
        || matches_model_family(base, "o4")
}

/// 判断「模型 + 有效推理强度」组合是否会拒收 `temperature: 0.0`：
/// - `o1` / `o3` / `o4` 系列与 GPT-5.0 系列（`gpt-5` / `gpt-5-mini` / `gpt-5-nano`）：拒收 `temperature`；
/// - GPT-5.1..=5.4（非 `-pro`/`-codex`）：默认 `reasoning.effort=none`，仅在显式开启推理时拒收；
/// - GPT-5.5+（如 `gpt-5.5` / `gpt-5.6`）：默认开启推理（`medium`），仅在显式关闭推理（`-none`/`-zero`）时保留 `temperature: 0.0`。
fn should_omit_temperature(model_name: &str, effort_kw: Option<&str>) -> bool {
    let lower = model_name.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if matches_model_family(base, "o1")
        || matches_model_family(base, "o3")
        || matches_model_family(base, "o4")
    {
        return true;
    }
    if !matches_model_family(base, "gpt-5") {
        return false;
    }
    let Some(minor) = base.strip_prefix("gpt-5.").and_then(|rest| {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().ok()
    }) else {
        return true;
    };
    if minor == 0 || base.contains("-pro") || base.contains("-codex") {
        return true;
    }
    match effort_kw {
        Some("none") => false,
        Some(_) => true,
        None => minor >= 5,
    }
}

/// GPT-5.x 与 o 系列模型在严格 OpenAI `/chat/completions` 端点上要求使用 `max_completion_tokens` 而非 `max_tokens`。
fn openai_max_tokens_key(model_name: &str) -> &'static str {
    if is_openai_reasoning_family(model_name) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    }
}

fn parsed_url_has_userinfo(url: &reqwest::Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

async fn resolve_direct_target(
    client: &Client,
    model: &ModelIden,
    cached_url: Option<&reqwest::Url>,
    has_explicit_base_url: bool,
    has_explicit_key: bool,
) -> Result<Option<(reqwest::Url, Option<String>)>, LlmError> {
    if let Some(url) = cached_url {
        // 若 URL 自身已携带 Basic Auth userinfo，绝不额外附加环境变量里的 Bearer key，
        // 避免 reqwest 发送重复的 `Authorization` 请求头导致严格网关 400。
        let bearer = if parsed_url_has_userinfo(url) {
            None
        } else {
            let target = client
                .resolve_service_target(model.clone())
                .await
                .map_err(|e| format_exec_error("genai/resolve", e, true))?;
            resolve_direct_bearer(&target.auth, model.adapter_kind)?
        };
        return Ok(Some((url.clone(), bearer)));
    }
    // 仅在调用方未显式传入 `base_url` 时才按次检查 `GENAI_{n}_ENDPOINT`（与 `GENAI_{n}_API_KEY`
    // 同步解析，绝不把轮换后的新密钥发给旧端点，也不让环境变量覆盖显式配置的干净端点）。
    if !has_explicit_base_url && let AdapterKind::Custom(n) = model.adapter_kind {
        let env_name = format!("GENAI_{n}_ENDPOINT");
        if let Ok(raw) = std::env::var(&env_name)
            && !raw.trim().is_empty()
        {
            let (norm, flags) = validate_endpoint_url(&raw, &env_name, model.adapter_kind)?;
            if flags.has_userinfo && has_explicit_key {
                return Err(LlmError(format!(
                    "{env_name} 包含 Basic Auth userinfo 时不能同时指定 key（两者共用 Authorization 请求头）"
                )));
            }
            if flags.has_any() {
                let url = openai_chat_completions_url(&norm)?;
                let bearer = if flags.has_userinfo {
                    None
                } else {
                    let target = client
                        .resolve_service_target(model.clone())
                        .await
                        .map_err(|e| format_exec_error("genai/resolve", e, true))?;
                    resolve_direct_bearer(&target.auth, model.adapter_kind)?
                };
                return Ok(Some((url, bearer)));
            }
        }
    }
    Ok(None)
}

async fn exec_openai_direct_raw(
    http: &reqwest::Client,
    kind: AdapterKind,
    url: &reqwest::Url,
    bearer: Option<&str>,
    payload: &Value,
) -> Result<Value, DirectCallError> {
    let url_has_userinfo = parsed_url_has_userinfo(url);
    let mut attempt = 1;
    let mut next_retry_after: Option<std::time::Duration> = None;
    loop {
        if attempt > 1 {
            crate::llm::retry_backoff(attempt, next_retry_after.take()).await;
        }
        let mut rb = http.post(url.clone()).json(payload);
        // 防御性确保只发送一种 Authorization 方案：URL 含 userinfo 时由 reqwest 负责 Basic 头，绝不追加 Bearer。
        if !url_has_userinfo && let Some(tok) = bearer {
            rb = rb.bearer_auth(tok);
        }
        if kind == AdapterKind::GithubCopilot {
            rb = rb.header("Accept", "application/vnd.github+json");
        }
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(req_err) => {
                if attempt < crate::llm::MAX_ATTEMPTS && is_transient_reqwest_error(&req_err) {
                    attempt += 1;
                    continue;
                }
                return Err(DirectCallError::Transport(sanitize_reqwest_error(req_err)));
            }
        };
        let status = resp.status();
        if !status.is_success() {
            if attempt < crate::llm::MAX_ATTEMPTS && crate::llm::retryable_status(status.as_u16()) {
                next_retry_after = crate::llm::parse_retry_after(resp.headers());
                attempt += 1;
                continue;
            }
            // 已拿到永久性 HTTP 错误（如 401/403/400/422）：读 body 仅用于尽力检测 `top_k` 拒收，
            // 读体失败绝不触发重试，也不掩盖已收到的 HTTP 状态码。
            let top_k_rejected = if matches!(status.as_u16(), 400 | 422) {
                resp.text()
                    .await
                    .ok()
                    .is_some_and(|b| is_top_k_rejected_status_body(status.as_u16(), &b))
            } else {
                false
            };
            return Err(DirectCallError::HttpStatus {
                status,
                top_k_rejected,
            });
        }
        let body = match resp.text().await {
            Ok(b) => b,
            Err(req_err) => {
                if attempt < crate::llm::MAX_ATTEMPTS && is_transient_reqwest_error(&req_err) {
                    attempt += 1;
                    continue;
                }
                return Err(DirectCallError::Transport(sanitize_reqwest_error(req_err)));
            }
        };
        return serde_json::from_str::<Value>(&body).map_err(|_| DirectCallError::InvalidJson);
    }
}

/// 仅剥离首个 `<think>...</think>` 推理块（对齐 genai 的 `extract_think`），
/// 保留正文/转写 JSON 单元格中可能出现的字面 `<think>…</think>` 标签。
fn strip_first_think_block(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(start) = trimmed.find("<think>") {
        let after_open = start + "<think>".len();
        if let Some(rel_end) = trimmed[after_open..].find("</think>") {
            let end = after_open + rel_end + "</think>".len();
            let before = &trimmed[..start];
            let after = trimmed[end..].trim_start();
            return format!("{before}{after}").trim().to_string();
        }
    }
    trimmed.to_string()
}

fn extract_openai_message_content(msg: &Value) -> Option<String> {
    // 对齐 genai OpenAIAdapter：只要 `reasoning_content` 或 `reasoning` 为字符串（哪怕是空串 `""`），
    // 即视作服务端已提供独立推理字段，绝不剥离正文中的字面 `<think>…</think>` 标签。
    let has_reasoning_field = ["reasoning_content", "reasoning"]
        .iter()
        .any(|k| msg.get(*k).and_then(Value::as_str).is_some());
    let raw = match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut joined = String::new();
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    joined.push_str(t);
                }
            }
            joined
        }
        _ => return None,
    };
    let cleaned = if has_reasoning_field {
        raw.trim().to_string()
    } else {
        strip_first_think_block(&raw)
    };
    (!cleaned.is_empty()).then_some(cleaned)
}

fn parse_openai_direct_usage(body: &Value, adapter_kind: AdapterKind) -> Usage {
    let u = body.get("usage");
    let mut completion_tokens = u
        .and_then(|v| v.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // 对齐 genai xAI 适配器：Grok 把 reasoning_tokens 单独计在 completion_tokens_details 里，需加回总输出 token
    if adapter_kind == AdapterKind::Xai
        && let Some(reasoning_tokens) = u
            .and_then(|v| v.get("completion_tokens_details"))
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
    {
        completion_tokens = completion_tokens.saturating_add(reasoning_tokens);
    }
    Usage {
        prompt_tokens: u
            .and_then(|v| v.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completion_tokens,
    }
}

fn parse_openai_direct_chat(
    body: &Value,
    adapter_kind: AdapterKind,
) -> Result<ChatResult, LlmError> {
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            LlmError("genai/chat 响应缺少 choices（response details redacted）".into())
        })?;
    let msg = choice.get("message").ok_or_else(|| {
        LlmError("genai/chat 响应缺少 message（response details redacted）".into())
    })?;
    let content = extract_openai_message_content(msg);
    let mut tool_calls = Vec::new();
    match msg.get("tool_calls") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for tc in arr {
                let id = tc.get("id").and_then(Value::as_str).ok_or_else(|| {
                    LlmError(
                        "genai/chat 响应中 tool_calls 缺少合法 id（response details redacted）"
                            .into(),
                    )
                })?;
                let call_type = match tc.get("type") {
                    None => "function",
                    Some(v) => v.as_str().ok_or_else(|| {
                        LlmError(
                            "genai/chat 响应中 tool_calls.type 非法（response details redacted）"
                                .into(),
                        )
                    })?,
                };
                let func = tc
                    .get("function")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        LlmError(
                            "genai/chat 响应中 tool_calls 缺少 function（response details redacted）"
                                .into(),
                        )
                    })?;
                let name = func
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        LlmError(
                            "genai/chat 响应中 tool_calls 缺少 function.name（response details redacted）"
                                .into(),
                        )
                    })?;
                let arguments = match func.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) => "{}".into(),
                    Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                    None => {
                        return Err(LlmError(
                            "genai/chat 响应中 tool_calls 缺少 function.arguments（response details redacted）"
                                .into(),
                        ));
                    }
                };
                tool_calls.push(ToolCall {
                    id: id.to_string(),
                    call_type: call_type.to_string(),
                    function: ToolCallFunction {
                        name: name.to_string(),
                        arguments,
                    },
                });
            }
        }
        Some(_) => {
            return Err(LlmError(
                "genai/chat 响应中 tool_calls 不是数组（response details redacted）".into(),
            ));
        }
    }
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(ChatResult {
        message: AssistantMessage {
            content,
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
        },
        finish_reason,
        usage: parse_openai_direct_usage(body, adapter_kind),
    })
}

fn openai_image_part(img: &[u8]) -> Value {
    use base64::Engine;
    let mime = crate::llm::detect_image_mime(img);
    let b64 = base64::engine::general_purpose::STANDARD.encode(img);
    json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{mime};base64,{b64}") }
    })
}

fn openai_responses_image_part(img: &[u8]) -> Value {
    use base64::Engine;
    let mime = crate::llm::detect_image_mime(img);
    let b64 = base64::engine::general_purpose::STANDARD.encode(img);
    json!({
        "type": "input_image",
        "detail": "auto",
        "image_url": format!("data:{mime};base64,{b64}")
    })
}

fn to_chat_completions_tools(tools: &Value) -> Option<Vec<Value>> {
    let arr = tools.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let f = t.get("function").unwrap_or(t);
        let Some(name) = f.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut func = json!({ "name": name });
        if let Some(desc) = f.get("description").and_then(Value::as_str) {
            func["description"] = json!(desc);
        }
        if let Some(params) = f.get("parameters") {
            func["parameters"] = params.clone();
        }
        if let Some(strict) = f.get("strict").and_then(Value::as_bool) {
            func["strict"] = json!(strict);
        }
        out.push(json!({
            "type": "function",
            "function": func,
        }));
    }
    (!out.is_empty()).then_some(out)
}

fn to_responses_tools(tools: &Value) -> Option<Vec<Value>> {
    let arr = tools.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let f = t.get("function").unwrap_or(t);
        let Some(name) = f.get("name").and_then(Value::as_str) else {
            continue;
        };
        // 对齐 genai OpenAIRespAdapter：显式发送 `strict: false`（除非调用方显式指定），
        // 避免 OpenAI Responses API 将 schema 归一化为 strict mode 导致可选参数变成必填。
        let strict = f.get("strict").and_then(Value::as_bool).unwrap_or(false);
        let mut item = json!({
            "type": "function",
            "name": name,
            "strict": strict,
        });
        if let Some(desc) = f.get("description").and_then(Value::as_str) {
            item["description"] = json!(desc);
        }
        if let Some(params) = f.get("parameters") {
            item["parameters"] = params.clone();
        }
        out.push(item);
    }
    (!out.is_empty()).then_some(out)
}

/// 为无状态 Responses 多轮工具调用生成「完整会话前缀 + 当前 assistant 回合」的 SHA-256 键：
/// 即使上游网关（如部分 vLLM 工具解析器）在不同并发会话或不同回合中复用了相同的 `call_id`，
/// 也不会发生跨会话覆盖或串台。
fn responses_turn_replay_key(
    prefix_messages: &[Message],
    assistant_content: Option<&str>,
    tool_calls: &[ToolCall],
) -> [u8; 32] {
    let payload =
        serde_json::to_vec(&(prefix_messages, assistant_content, tool_calls)).unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, &payload);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// 无状态 Responses API（`store: false`）多轮工具调用的输出项回放表：
/// 按「会话前缀 + 当前回合」的 SHA-256 指纹保存规范化后的 `output` 数组（保留 `reasoning` / `message`
/// 与规范化 `function_call` 的原始交错/尾随顺序及完整字段）。
/// 仅淘汰闲置超过 30 分钟的已结束会话条目，绝不因高并发流量驱逐活跃会话。
const REPLAY_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

struct ReplayTurn {
    output_items: Vec<Value>,
    last_accessed: Instant,
}

#[derive(Default)]
struct ReasoningReplayCache {
    by_turn: HashMap<[u8; 32], ReplayTurn>,
}

impl ReasoningReplayCache {
    fn insert(&mut self, turn_key: [u8; 32], output_items: Vec<Value>) {
        if output_items.is_empty() {
            return;
        }
        let now = Instant::now();
        self.by_turn
            .retain(|_, turn| now.saturating_duration_since(turn.last_accessed) < REPLAY_IDLE_TTL);
        self.by_turn.insert(
            turn_key,
            ReplayTurn {
                output_items,
                last_accessed: now,
            },
        );
    }

    fn touch_and_get(&mut self, turn_key: &[u8; 32]) -> Option<Vec<Value>> {
        let turn = self.by_turn.get_mut(turn_key)?;
        turn.last_accessed = Instant::now();
        Some(turn.output_items.clone())
    }
}

struct ParsedResponses {
    chat: ChatResult,
    /// 本轮含工具调用时的规范化 `output` 数组（按原序保留 reasoning / message / 规范化 function_call），
    /// 供下一轮无状态工具跟进原样回放。
    replay_output: Option<Vec<Value>>,
}

fn parse_openai_direct_responses(body: &Value) -> Result<ParsedResponses, LlmError> {
    let output = body
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            LlmError("genai/responses 响应缺少 output 数组（response details redacted）".into())
        })?;
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut normalized_output = Vec::with_capacity(output.len());
    for item in output {
        let Some(item_type) = item.get("type").and_then(Value::as_str) else {
            normalized_output.push(item.clone());
            continue;
        };
        match item_type {
            "message" => {
                match item.get("content") {
                    None | Some(Value::Null) => {}
                    Some(Value::Array(parts)) => {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                text_parts.push(t);
                            }
                        }
                    }
                    Some(_) => {
                        return Err(LlmError(
                            "genai/responses 响应中 message.content 不是数组（response details redacted）"
                                .into(),
                        ));
                    }
                }
                normalized_output.push(item.clone());
            }
            "function_call" => {
                let id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        LlmError(
                            "genai/responses 响应中 function_call 缺少 call_id（response details redacted）"
                                .into(),
                        )
                    })?;
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        LlmError(
                            "genai/responses 响应中 function_call 缺少 name（response details redacted）"
                                .into(),
                        )
                    })?;
                let arguments = match item.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) => "{}".into(),
                    Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                    None => {
                        return Err(LlmError(
                            "genai/responses 响应中 function_call 缺少 arguments（response details redacted）"
                                .into(),
                        ));
                    }
                };
                // 保留原始 item 的其他字段（如 `id`），但规范化 `call_id` 与字符串形态的 `arguments`，
                // 确保回放给严格校验 Responses input schema 的端点时不会因对象 arguments 或缺失 call_id 被拒。
                let mut norm_fc = item.clone();
                if let Some(obj) = norm_fc.as_object_mut() {
                    obj.insert("call_id".into(), Value::String(id.to_string()));
                    obj.insert("name".into(), Value::String(name.to_string()));
                    obj.insert("arguments".into(), Value::String(arguments.clone()));
                }
                normalized_output.push(norm_fc);
                tool_calls.push(ToolCall {
                    id: id.to_string(),
                    call_type: "function".into(),
                    function: ToolCallFunction {
                        name: name.to_string(),
                        arguments,
                    },
                });
            }
            _ => {
                normalized_output.push(item.clone());
            }
        }
    }
    // Responses API 已把推理放在独立的 `{"type":"reasoning"}` 输出项中，
    // 答案文本中的 `<think>…</think>` 可能是转写表格的字面内容，按 genai 行为原样保留。
    let joined = text_parts.join("");
    let content = (!joined.is_empty()).then_some(joined);
    let finish_reason = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let u = body.get("usage");
    let usage = Usage {
        prompt_tokens: u
            .and_then(|v| v.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completion_tokens: u
            .and_then(|v| v.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    };
    let replay_output = (!tool_calls.is_empty()).then_some(normalized_output);
    Ok(ParsedResponses {
        chat: ChatResult {
            message: AssistantMessage {
                content,
                tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            },
            finish_reason,
            usage,
        },
        replay_output,
    })
}

fn to_usage(u: &genai::chat::Usage) -> Usage {
    Usage {
        prompt_tokens: u.prompt_tokens.unwrap_or(0).max(0) as u64,
        completion_tokens: u.completion_tokens.unwrap_or(0).max(0) as u64,
    }
}

// ── 文本裁决适配器 ──

pub struct GenaiChat {
    client: Client,
    http: reqwest::Client,
    model: ModelIden,
    /// 走 genai 通道透传的私有确定性旋钮（DeepSeek thinking disabled + 可能的 Qwen fix）。
    extra_body: Option<Value>,
    /// 走直连 OpenAI `/chat/completions` 通道时透传的私有旋钮（无需 Qwen `-max` 绕过）。
    direct_extra_body: Option<Value>,
    has_explicit_base_url: bool,
    has_explicit_key: bool,
    direct_openai_url: Option<reqwest::Url>,
    redact_error_body: bool,
    /// 直连无状态 `/responses` 工具多轮调用时按「会话前缀 + 回合」暂存并回放规范化输出项。
    reasoning_replay: Mutex<ReasoningReplayCache>,
}

impl GenaiChat {
    pub fn new(cfg: &ProviderConfig) -> Result<Arc<Self>, LlmError> {
        let built = build_client(cfg)?;
        let mut direct_extra = Map::new();
        if built.kind == AdapterKind::DeepSeek {
            // 绕开 reasoning_content 回传的 400 雷（与裸 API 客户端一致）
            direct_extra.insert("thinking".into(), json!({ "type": "disabled" }));
        }
        let mut extra = direct_extra.clone();
        if needs_qwen_effort_fix(built.kind, &cfg.model) {
            qwen_fix_entries(&mut extra, &cfg.model);
        }
        Ok(Arc::new(Self {
            client: built.client,
            http: built.http,
            model: built.model,
            extra_body: if extra.is_empty() {
                None
            } else {
                Some(Value::Object(extra))
            },
            direct_extra_body: if direct_extra.is_empty() {
                None
            } else {
                Some(Value::Object(direct_extra))
            },
            has_explicit_base_url: built.has_explicit_base_url,
            has_explicit_key: built.has_explicit_key,
            direct_openai_url: built.direct_openai_url,
            redact_error_body: built.redact_error_body,
            reasoning_replay: Mutex::new(ReasoningReplayCache::default()),
        }))
    }

    fn record_responses_replay(
        &self,
        prefix_messages: &[Message],
        chat: &ChatResult,
        replay_output: Option<Vec<Value>>,
    ) {
        let (Some(output_items), Some(tcs)) = (replay_output, chat.message.tool_calls.as_deref())
        else {
            return;
        };
        let key = responses_turn_replay_key(prefix_messages, chat.message.content.as_deref(), tcs);
        let mut cache = self
            .reasoning_replay
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.insert(key, output_items);
    }

    fn build_direct_chat_payload(&self, messages: &[Message], tools: &Value) -> Value {
        let (model_name, effort_kw) = resolve_direct_model_and_effort(&self.model);
        if self.model.adapter_kind == AdapterKind::OpenAIResp {
            let mut instructions: Option<String> = None;
            let mut input: Vec<Value> = Vec::with_capacity(messages.len());
            let mut replay_guard = self
                .reasoning_replay
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (idx, m) in messages.iter().enumerate() {
                match m {
                    Message::System { content } => {
                        instructions = Some(match instructions.take() {
                            Some(prev) => format!("{prev}\n{content}"),
                            None => content.clone(),
                        });
                    }
                    Message::User { content } => {
                        input.push(json!({ "role": "user", "content": content }));
                    }
                    Message::Assistant {
                        content,
                        tool_calls,
                    } => {
                        if let Some(tcs) = tool_calls
                            && !tcs.is_empty()
                        {
                            let turn_key = responses_turn_replay_key(
                                &messages[..idx],
                                content.as_deref(),
                                tcs,
                            );
                            // 按「会话前缀 + 当前回合」精确回放规范化后的服务端 `output` 数组
                            //（保留前置/交错/尾随 reasoning、交错 commentary message 与规范化 function_call）。
                            if let Some(output_items) = replay_guard.touch_and_get(&turn_key) {
                                input.extend(output_items);
                                continue;
                            }
                            if let Some(c) = content
                                && !c.is_empty()
                            {
                                input.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{ "type": "output_text", "text": c }]
                                }));
                            }
                            for tc in tcs {
                                input.push(json!({
                                    "type": "function_call",
                                    "call_id": tc.id,
                                    "name": tc.function.name,
                                    "arguments": tc.function.arguments,
                                }));
                            }
                        } else {
                            input.push(json!({
                                "type": "message",
                                "role": "assistant",
                                "content": [{ "type": "output_text", "text": content.as_deref().unwrap_or("") }]
                            }));
                        }
                    }
                    Message::Tool {
                        tool_call_id,
                        content,
                    } => {
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": tool_call_id,
                            "output": content,
                        }));
                    }
                }
            }
            drop(replay_guard);
            let mut body = json!({
                "store": false,
                "model": model_name,
                "input": input,
                "stream": false,
            });
            if let Some(inst) = instructions {
                body["instructions"] = json!(inst);
            }
            if !should_omit_temperature(&model_name, effort_kw) {
                body["temperature"] = json!(0.0);
            }
            if let Some(kw) = effort_kw {
                body["reasoning"] = json!({ "effort": kw });
            }
            if let Some(resp_tools) = to_responses_tools(tools) {
                body["tools"] = Value::Array(resp_tools);
                body["tool_choice"] = json!("required");
                if is_openai_reasoning_family(&model_name) || effort_kw.is_some() {
                    body["include"] = json!(["reasoning.encrypted_content"]);
                }
            }
            if let Some(Value::Object(extra)) = &self.direct_extra_body
                && let Some(obj) = body.as_object_mut()
            {
                for (k, v) in extra {
                    obj.insert(k.clone(), v.clone());
                }
            }
            return body;
        }

        let mut body = json!({
            "model": model_name,
            "messages": messages,
            "stream": false,
        });
        if !should_omit_temperature(&model_name, effort_kw) {
            body["temperature"] = json!(0.0);
        }
        apply_direct_reasoning_effort(&mut body, self.model.adapter_kind, effort_kw);
        if self.model.adapter_kind == AdapterKind::Fireworks {
            body[openai_max_tokens_key(&model_name)] = json!(512_000);
        }
        if let Some(chat_tools) = to_chat_completions_tools(tools) {
            body["tools"] = Value::Array(chat_tools);
            body["tool_choice"] = json!("required");
        }
        if let Some(Value::Object(extra)) = &self.direct_extra_body
            && let Some(obj) = body.as_object_mut()
        {
            for (k, v) in extra {
                obj.insert(k.clone(), v.clone());
            }
        }
        body
    }
}

/// 项目 OpenAI 风格 messages → genai ChatRequest（system 抽出、assistant tool_calls
/// / tool role 转 genai 原生形状）。
fn to_chat_request(messages: &[Message], tools: &Value) -> ChatRequest {
    let mut system: Option<String> = None;
    let mut msgs: Vec<ChatMessage> = Vec::with_capacity(messages.len());

    for m in messages {
        match m {
            Message::System { content } => {
                system = Some(match system.take() {
                    Some(prev) => format!("{prev}\n{content}"),
                    None => content.clone(),
                });
            }
            Message::User { content } => msgs.push(ChatMessage::user(content.clone())),
            Message::Assistant {
                content,
                tool_calls,
            } => match tool_calls {
                Some(tcs) if !tcs.is_empty() => {
                    let gtcs: Vec<genai::chat::ToolCall> =
                        tcs.iter().map(to_genai_tool_call).collect();
                    msgs.push(ChatMessage::assistant(MessageContent::from_tool_calls(
                        gtcs,
                    )));
                }
                _ => {
                    msgs.push(ChatMessage::assistant(content.clone().unwrap_or_default()));
                }
            },
            Message::Tool {
                tool_call_id,
                content,
            } => {
                msgs.push(ChatMessage::tool(ToolResponse::new(
                    tool_call_id.clone(),
                    content.clone(),
                )));
            }
        }
    }

    let mut req = ChatRequest::new(msgs);
    if let Some(s) = system {
        req = req.with_system(s);
    }
    if let Some(tool_list) = to_genai_tools(tools) {
        req = req.with_tools(tool_list);
    }
    req
}

fn to_genai_tool_call(tc: &ToolCall) -> genai::chat::ToolCall {
    genai::chat::ToolCall {
        call_id: tc.id.clone(),
        fn_name: tc.function.name.clone(),
        // arguments 是 JSON 字符串；解析失败退化成 null（genai 侧仍原样发出）
        fn_arguments: serde_json::from_str(&tc.function.arguments).unwrap_or(Value::Null),
        thought_signatures: None,
    }
}

/// OpenAI tools 数组 `[{type:function, function:{name,description,parameters}}]` → genai Tool。
fn to_genai_tools(tools: &Value) -> Option<Vec<Tool>> {
    let arr = tools.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let f = t.get("function").unwrap_or(t);
        let Some(name) = f.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut tool = Tool::new(name.to_string());
        if let Some(desc) = f.get("description").and_then(Value::as_str) {
            tool = tool.with_description(desc.to_string());
        }
        if let Some(params) = f.get("parameters") {
            tool = tool.with_schema(params.clone());
        }
        out.push(tool);
    }
    (!out.is_empty()).then_some(out)
}

fn chat_options(model: &ModelIden, extra_body: &Option<Value>) -> ChatOptions {
    let (model_name, effort_kw) = resolve_direct_model_and_effort(model);
    let mut opts = ChatOptions::default()
        .with_tool_choice(ToolChoice::Required)
        .with_capture_usage(true)
        // reasoning 模型（MiniMax / DeepSeek-R1 / QwQ…）会把 <think>…</think> 混进正文，
        // 让 genai 把它剥进独立 reasoning_content，content/first_text 只留干净裁决正文。
        .with_normalize_reasoning_content(true);
    if !should_omit_temperature(&model_name, effort_kw) {
        opts = opts.with_temperature(0.0);
    }
    if let Some(eb) = extra_body {
        opts = opts.with_extra_body(eb.clone());
    }
    opts
}

#[async_trait]
impl ChatClient for GenaiChat {
    async fn chat(&self, messages: &[Message], tools: &Value) -> Result<ChatResult, LlmError> {
        if let Some((url, bearer)) = resolve_direct_target(
            &self.client,
            &self.model,
            self.direct_openai_url.as_ref(),
            self.has_explicit_base_url,
            self.has_explicit_key,
        )
        .await?
        {
            let body = self.build_direct_chat_payload(messages, tools);
            let json_resp = exec_openai_direct_raw(
                &self.http,
                self.model.adapter_kind,
                &url,
                bearer.as_deref(),
                &body,
            )
            .await
            .map_err(|e| e.into_llm_error("genai/chat"))?;
            return if self.model.adapter_kind == AdapterKind::OpenAIResp {
                let parsed = parse_openai_direct_responses(&json_resp)?;
                self.record_responses_replay(messages, &parsed.chat, parsed.replay_output);
                Ok(parsed.chat)
            } else {
                parse_openai_direct_chat(&json_resp, self.model.adapter_kind)
            };
        }

        let req = to_chat_request(messages, tools);
        let opts = chat_options(&self.model, &self.extra_body);
        let resp = exec_with_retry(
            &self.client,
            &self.model,
            &req,
            &opts,
            "genai/chat",
            self.redact_error_body,
        )
        .await?;

        let usage = to_usage(&resp.usage);
        let finish_reason = resp
            .stop_reason
            .as_ref()
            .map(|s| s.raw().to_string())
            .unwrap_or_default();
        let content = resp.first_text().map(str::to_string);
        let tool_calls: Vec<ToolCall> = resp
            .into_tool_calls()
            .into_iter()
            .map(from_genai_tool_call)
            .collect();

        Ok(ChatResult {
            message: AssistantMessage {
                content,
                tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            },
            finish_reason,
            usage,
        })
    }
}

fn from_genai_tool_call(tc: genai::chat::ToolCall) -> ToolCall {
    ToolCall {
        id: tc.call_id,
        call_type: "function".into(),
        function: ToolCallFunction {
            name: tc.fn_name,
            // 回项目侧统一是 JSON 字符串
            arguments: serde_json::to_string(&tc.fn_arguments).unwrap_or_else(|_| "{}".into()),
        },
    }
}

// ── 视觉裁决适配器 ──

/// 判断自定义 `base_url` 是否指向阿里云 DashScope / Model Studio 兼容端点：
/// - `dashscope.aliyuncs.com` 及子域（如 `cn-hongkong.dashscope.aliyuncs.com`）
/// - 区域变体 `dashscope-<region>.aliyuncs.com`（如 `dashscope-intl`、`dashscope-us`）
/// - Model Studio 工作空间域名 `<workspace>.<region>.maas.aliyuncs.com`
fn is_dashscope_endpoint(base_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let Some(prefix) = h.strip_suffix(".aliyuncs.com") else {
        return false;
    };
    let Some(last_label) = prefix.rsplit('.').next() else {
        return false;
    };
    last_label == "dashscope" || last_label.starts_with("dashscope-") || last_label == "maas"
}

/// 已知严格按 OpenAI chat/completions schema 校验、拒收顶层 `top_k` 的官方端点域名。
/// 通过 `openai` 适配器指向这些域名时直接跳过 `top_k`，避免首次 400 往返。
fn is_strict_no_top_k_host(base_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "api.openai.com"
            | "api.groq.com"
            | "api.x.ai"
            | "api.deepseek.com"
            | "api.minimaxi.com"
            | "api.minimax.io"
            | "api.minimax.chat"
            | "generativelanguage.googleapis.com"
    ) || h.ends_with(".openai.azure.com")
        || h.ends_with(".cognitiveservices.azure.com")
}

/// 判断是否应默认透传顶层 `top_k=1`：
/// - DashScope / Model Studio 官方域名（无论 adapter）→ true；
/// - 已知严格 OpenAI schema 官方域名（OpenAI / Azure OpenAI / Groq / xAI / DeepSeek / MiniMax / Gemini）→ false；
/// - `Aliyun` / `Anthropic` / `OpenRouter` / `Fireworks` / `Together` / `Nebius` / `Omlx` / `AtlasCloud` / `Custom(_)` → true
///   （覆盖经 `GENAI_{n}_ENDPOINT` 环境变量配置且使用不透明别名的 DashScope 反代以及支持 `top_k` 的多模型聚合网关）；
/// - 任意 OpenAI `/chat/completions` 兼容适配器配自定义非严格 `base_url`（如经 `groq` / `openai` 指向私有 DashScope 反代）→ true；
///   若自定义网关实际为严格 OpenAI 协议并明确拒收 `top_k`，`GenaiVision` 会自动摘除 `top_k` 重试一次，
///   仅在重试成功后记忆 `drop_top_k`。
fn supports_top_k(kind: AdapterKind, base_url: Option<&str>) -> bool {
    if base_url.is_some_and(is_dashscope_endpoint) {
        return true;
    }
    if base_url.is_some_and(is_strict_no_top_k_host) {
        return false;
    }
    matches!(
        kind,
        AdapterKind::Aliyun
            | AdapterKind::Anthropic
            | AdapterKind::OpenRouter
            | AdapterKind::Fireworks
            | AdapterKind::Together
            | AdapterKind::Nebius
            | AdapterKind::Omlx
            | AdapterKind::AtlasCloud
            | AdapterKind::Custom(_)
    ) || (base_url.is_some() && is_openai_chat_completions_adapter(kind))
}

/// 在纯错误消息文本中检测「明确拒收 `top_k` 参数」的短语，
/// 避免把在校验错误中回显的整段请求体（如 `{"model":"x","top_k":1}`）误判为拒收 `top_k`。
fn message_explicitly_rejects_top_k(msg: &str) -> bool {
    static REJECT_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)\b(?:unrecognized|unknown|unsupported|unexpected|invalid|disallowed|forbidden|extra)\s+(?:request\s+)?(?:parameter|param|field|argument|arg|property|key|input|keyword)s?(?:\s+(?:supplied|(?:is|are)\s+not\s+(?:permitted|allowed|supported)))?\s*(?:[:=]\s*)?['"`]?top_k['"`]?(?:\b|['"`])"#,
        )
        .expect("valid top_k reject-before regex")
    });
    static REJECT_AFTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(?:\b|['"`])top_k['"`]?\s+(?:(?:is|are)\s+)?(?:not\s+(?:supported|allowed|permitted|recognized|accepted|valid)|was\s+unexpected|extra\s+(?:inputs?|fields?)\s+(?:are\s+)?not\s+(?:permitted|allowed)|unsupported|unknown|unrecognized|invalid|disallowed|forbidden)\b"#,
        )
        .expect("valid top_k reject-after regex")
    });
    REJECT_BEFORE.is_match(msg) || REJECT_AFTER.is_match(msg)
}

/// 结构化识别 HTTP 400/422 响应体是否**明确**因 `top_k` 字段被拒：
/// 1. OpenAI/Azure 风格 `{ "error": { "param": ... } }`：`param` 存在时仅认 `"top_k"`（为其他字段如 `"max_tokens"` 时直接返回 false）；
/// 2. FastAPI/Pydantic/vLLM 风格 `{ "detail": [ { "loc": [...] } ] }`：仅检 `loc` 末段是否为 `"top_k"`，绝不扫描回显的 `"input"`；
/// 3. JSON 错误文案字段（`error.message` / `error` / `detail` / `message`）或非 JSON 纯文本：仅匹配显式参数拒绝短语。
fn is_top_k_rejected_status_body(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(err) = v.get("error") {
            if let Some(s) = err.as_str() {
                return message_explicitly_rejects_top_k(s);
            }
            if let Some(obj) = err.as_object() {
                if let Some(param) = obj.get("param").and_then(Value::as_str) {
                    return param.eq_ignore_ascii_case("top_k");
                }
                if let Some(msg) = obj.get("message").and_then(Value::as_str) {
                    return message_explicitly_rejects_top_k(msg);
                }
            }
        }
        if let Some(detail) = v.get("detail") {
            if let Some(arr) = detail.as_array() {
                return arr.iter().any(|item| {
                    let Some(loc) = item.get("loc").and_then(Value::as_array) else {
                        return false;
                    };
                    match loc.as_slice() {
                        [field] => field
                            .as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("top_k")),
                        [scope, field] => {
                            scope
                                .as_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case("body"))
                                && field
                                    .as_str()
                                    .is_some_and(|s| s.eq_ignore_ascii_case("top_k"))
                        }
                        _ => false,
                    }
                });
            }
            if let Some(s) = detail.as_str() {
                return message_explicitly_rejects_top_k(s);
            }
        }
        if let Some(msg) = v.get("message").and_then(Value::as_str) {
            return message_explicitly_rejects_top_k(msg);
        }
        return false;
    }
    message_explicitly_rejects_top_k(body)
}

/// 判断上游 genai 错误是否为 HTTP 400/422 明确拒收 `top_k` 参数（仅在内存中检测，不外泄响应体）。
fn is_top_k_rejected_error(err: &genai::Error) -> bool {
    let (status, body) = match err {
        genai::Error::WebModelCall {
            webc_error: genai::webc::Error::ResponseFailedStatus { status, body, .. },
            ..
        }
        | genai::Error::WebAdapterCall {
            webc_error: genai::webc::Error::ResponseFailedStatus { status, body, .. },
            ..
        }
        | genai::Error::HttpError { status, body, .. } => (status.as_u16(), body.as_str()),
        _ => return false,
    };
    is_top_k_rejected_status_body(status, body)
}

pub struct GenaiVision {
    client: Client,
    http: reqwest::Client,
    model: ModelIden,
    /// 含 `top_k=1`（及可能的 Qwen fix）的视觉私有旋钮。
    extra_body: Option<Value>,
    /// 去掉 `top_k` 后仍保留的其他视觉私有旋钮（如 Qwen fix），供严格 OpenAI 反代拒收 `top_k` 时回落。
    extra_body_no_top_k: Option<Value>,
    /// 本次配置是否尝试发送 `top_k=1`。
    send_top_k: bool,
    /// 运行期仅在「上游明确拒收 `top_k` 且去掉 `top_k` 重试成功」后置为 true，避免误伤无关 422。
    drop_top_k: AtomicBool,
    has_explicit_base_url: bool,
    has_explicit_key: bool,
    direct_openai_url: Option<reqwest::Url>,
    redact_error_body: bool,
}

impl GenaiVision {
    pub fn new(cfg: &ProviderConfig) -> Result<Arc<Self>, LlmError> {
        let built = build_client(cfg)?;
        let send_top_k = supports_top_k(built.kind, built.effective_base_url.as_deref());
        let mut base_extra = Map::new();
        if needs_qwen_effort_fix(built.kind, &cfg.model) {
            qwen_fix_entries(&mut base_extra, &cfg.model);
        }
        let extra_body_no_top_k = if base_extra.is_empty() {
            None
        } else {
            Some(Value::Object(base_extra.clone()))
        };
        if send_top_k {
            base_extra.insert("top_k".into(), json!(1));
        }
        let extra_body = if base_extra.is_empty() {
            None
        } else {
            Some(Value::Object(base_extra))
        };
        Ok(Arc::new(Self {
            client: built.client,
            http: built.http,
            model: built.model,
            extra_body,
            extra_body_no_top_k,
            send_top_k,
            drop_top_k: AtomicBool::new(false),
            has_explicit_base_url: built.has_explicit_base_url,
            has_explicit_key: built.has_explicit_key,
            direct_openai_url: built.direct_openai_url,
            redact_error_body: built.redact_error_body,
        }))
    }

    fn uses_top_k(&self) -> bool {
        self.send_top_k && !self.drop_top_k.load(Ordering::Relaxed)
    }

    fn options(&self, max_tokens: Option<u32>, with_top_k: bool) -> ChatOptions {
        let (model_name, effort_kw) = resolve_direct_model_and_effort(&self.model);
        let mut opts = ChatOptions::default()
            .with_capture_usage(true)
            .with_normalize_reasoning_content(true);
        if !should_omit_temperature(&model_name, effort_kw) {
            opts = opts.with_temperature(0.0);
        }
        let extra = if with_top_k {
            &self.extra_body
        } else {
            &self.extra_body_no_top_k
        };
        if let Some(eb) = extra {
            opts = opts.with_extra_body(eb.clone());
        }
        if let Some(mt) = max_tokens {
            opts = opts.with_max_tokens(mt);
        }
        opts
    }

    fn build_direct_vision_payload(
        &self,
        prompt: &str,
        imgs: &[&[u8]],
        max_tokens: Option<u32>,
        with_top_k: bool,
    ) -> Value {
        let (model_name, effort_kw) = resolve_direct_model_and_effort(&self.model);
        if self.model.adapter_kind == AdapterKind::OpenAIResp {
            let mut parts = Vec::with_capacity(1 + imgs.len());
            parts.push(json!({ "type": "input_text", "text": prompt }));
            for img in imgs {
                parts.push(openai_responses_image_part(img));
            }
            let mut body = json!({
                "store": false,
                "model": model_name,
                "input": [{ "role": "user", "content": parts }],
                "stream": false,
            });
            if !should_omit_temperature(&model_name, effort_kw) {
                body["temperature"] = json!(0.0);
            }
            if let Some(kw) = effort_kw {
                body["reasoning"] = json!({ "effort": kw });
            }
            if let Some(mt) = max_tokens {
                body["max_output_tokens"] = json!(mt);
            }
            if with_top_k {
                body["top_k"] = json!(1);
            }
            return body;
        }

        let mut parts = Vec::with_capacity(1 + imgs.len());
        parts.push(json!({ "type": "text", "text": prompt }));
        for img in imgs {
            parts.push(openai_image_part(img));
        }
        let mut body = json!({
            "model": model_name,
            "messages": [{ "role": "user", "content": parts }],
            "stream": false,
        });
        if !should_omit_temperature(&model_name, effort_kw) {
            body["temperature"] = json!(0.0);
        }
        apply_direct_reasoning_effort(&mut body, self.model.adapter_kind, effort_kw);
        let effective_max_tokens = max_tokens
            .or_else(|| (self.model.adapter_kind == AdapterKind::Fireworks).then_some(512_000));
        if let Some(mt) = effective_max_tokens {
            body[openai_max_tokens_key(&model_name)] = json!(mt);
        }
        if with_top_k {
            body["top_k"] = json!(1);
        }
        body
    }

    /// 返回 `(text_content, usage, redact_body, used_top_k_fallback)`。
    /// 注意：不在此处置位 `drop_top_k`，而是交由调用方校验完业务 JSON（裁决/重转写）后再置位，
    /// 防止回落请求返回 HTTP 200 错误信封或畸形正文时永久禁用 `top_k`。
    async fn exec_vision_parts(
        &self,
        prompt: &str,
        imgs: &[&[u8]],
        max_tokens: Option<u32>,
    ) -> Result<(String, Usage, bool, bool), LlmError> {
        let with_top_k = self.uses_top_k();
        if let Some((url, bearer)) = resolve_direct_target(
            &self.client,
            &self.model,
            self.direct_openai_url.as_ref(),
            self.has_explicit_base_url,
            self.has_explicit_key,
        )
        .await?
        {
            let payload = self.build_direct_vision_payload(prompt, imgs, max_tokens, with_top_k);
            let (json_resp, used_fallback) = match exec_openai_direct_raw(
                &self.http,
                self.model.adapter_kind,
                &url,
                bearer.as_deref(),
                &payload,
            )
            .await
            {
                Ok(v) => (v, false),
                Err(e) if with_top_k && e.is_top_k_rejected() => {
                    let fallback =
                        self.build_direct_vision_payload(prompt, imgs, max_tokens, false);
                    let v = exec_openai_direct_raw(
                        &self.http,
                        self.model.adapter_kind,
                        &url,
                        bearer.as_deref(),
                        &fallback,
                    )
                    .await
                    .map_err(|e2| e2.into_llm_error("genai/vision"))?;
                    (v, true)
                }
                Err(e) => return Err(e.into_llm_error("genai/vision")),
            };
            let parsed = if self.model.adapter_kind == AdapterKind::OpenAIResp {
                parse_openai_direct_responses(&json_resp)?.chat
            } else {
                parse_openai_direct_chat(&json_resp, self.model.adapter_kind)?
            };
            return Ok((
                parsed.message.content.unwrap_or_default(),
                parsed.usage,
                true,
                used_fallback,
            ));
        }

        let mut parts = Vec::with_capacity(1 + imgs.len());
        parts.push(ContentPart::from_text(prompt));
        for img in imgs {
            parts.push(image_part(img));
        }
        let req = ChatRequest::new(vec![ChatMessage::user(MessageContent::from_parts(parts))]);
        let opts = self.options(max_tokens, with_top_k);
        let (resp, used_fallback) =
            match exec_with_retry_raw(&self.client, &self.model, &req, &opts).await {
                Ok(resp) => (resp, false),
                Err(e) if with_top_k && is_top_k_rejected_error(&e) => {
                    let fallback_opts = self.options(max_tokens, false);
                    let resp = exec_with_retry_raw(&self.client, &self.model, &req, &fallback_opts)
                        .await
                        .map_err(|e2| {
                            format_exec_error("genai/vision", e2, self.redact_error_body)
                        })?;
                    (resp, true)
                }
                Err(e) => {
                    return Err(format_exec_error("genai/vision", e, self.redact_error_body));
                }
            };
        let usage = to_usage(&resp.usage);
        let content = resp.first_text().unwrap_or("").to_string();
        Ok((content, usage, self.redact_error_body, used_fallback))
    }
}

fn image_part(img: &[u8]) -> ContentPart {
    use base64::Engine;
    let mime = crate::llm::detect_image_mime(img);
    let b64 = base64::engine::general_purpose::STANDARD.encode(img);
    ContentPart::from_binary_base64(mime, b64, None)
}

fn vision_parse_error(label: &str, content: &str, redact_body: bool) -> LlmError {
    if redact_body {
        LlmError(format!("{label}（回复内容已脱敏）"))
    } else {
        LlmError(format!(
            "{label}: {}",
            content.chars().take(200).collect::<String>()
        ))
    }
}

#[async_trait]
impl VisionClient for GenaiVision {
    async fn judge_split_table(
        &self,
        img_a: &[u8],
        img_b: &[u8],
    ) -> Result<SplitTableVerdict, LlmError> {
        let (content, usage, redact, used_fallback) = self
            .exec_vision_parts(crate::llm::QWEN_PROMPT, &[img_a, img_b], None)
            .await?;
        let Some((verdict, reason)) = crate::llm::extract_verdict_json(&content) else {
            return Err(vision_parse_error(
                "视觉裁决回复不是合法裁决 JSON",
                &content,
                redact,
            ));
        };
        if used_fallback {
            self.drop_top_k.store(true, Ordering::Relaxed);
        }
        Ok(SplitTableVerdict {
            merge: verdict == "merge",
            reason,
            usage,
        })
    }

    async fn transcribe_table(
        &self,
        img: &[u8],
        cells_render: &str,
    ) -> Result<TableTranscription, LlmError> {
        let prompt = format!("{}\n\n{cells_render}", crate::llm::QWEN_TRANSCRIBE_PROMPT);
        let (content, usage, redact, used_fallback) =
            self.exec_vision_parts(&prompt, &[img], Some(4096)).await?;
        let Some(mut t) = crate::llm::extract_transcription_json(&content) else {
            return Err(vision_parse_error(
                "视觉重转写回复不是合法 JSON",
                &content,
                redact,
            ));
        };
        if used_fallback {
            self.drop_top_k.store(true, Ordering::Relaxed);
        }
        t.usage = usage;
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{Message, ToolCall, ToolCallFunction};
    use genai::adapter::AdapterKind;
    use serde_json::json;

    #[test]
    fn provider_maps_to_adapter_kind() {
        let cases = [
            ("deepseek", AdapterKind::DeepSeek),
            ("aliyun", AdapterKind::Aliyun),
            ("qwen", AdapterKind::Aliyun),
            ("dashscope", AdapterKind::Aliyun),
            ("openai", AdapterKind::OpenAI),
            ("anthropic", AdapterKind::Anthropic),
            ("ollama", AdapterKind::Ollama),
        ];
        for (p, want) in cases {
            let cfg = ProviderConfig {
                provider: Some(p.into()),
                model: "m".into(),
                ..Default::default()
            };
            assert_eq!(resolve_adapter(&cfg).unwrap(), want, "provider {p}");
        }
    }

    #[test]
    fn unknown_provider_errors() {
        let cfg = ProviderConfig {
            provider: Some("nope".into()),
            model: "m".into(),
            ..Default::default()
        };
        assert!(resolve_adapter(&cfg).is_err());
    }

    #[test]
    fn absent_provider_infers_from_model_name() {
        let cfg = ProviderConfig {
            provider: None,
            model: "deepseek-chat".into(),
            ..Default::default()
        };
        assert_eq!(resolve_adapter(&cfg).unwrap(), AdapterKind::DeepSeek);
    }

    #[test]
    fn qwen_effort_fix_gating() {
        // Qwen 家族 + 被剥后缀 → 需要绕过
        assert!(needs_qwen_effort_fix(AdapterKind::Aliyun, "qwen-vl-max"));
        assert!(needs_qwen_effort_fix(AdapterKind::Aliyun, "qwen-max"));
        // 用 openai 兼容端点跑 qwen，名字含 qwen 也命中
        assert!(needs_qwen_effort_fix(AdapterKind::OpenAI, "qwen-vl-max"));
        // DeepSeek 无此问题
        assert!(!needs_qwen_effort_fix(
            AdapterKind::DeepSeek,
            "deepseek-chat"
        ));
        // 合法的 OpenAI 推理后缀不该被 Qwen 绕过误伤
        assert!(!needs_qwen_effort_fix(AdapterKind::OpenAI, "o3-high"));
        // Qwen 但无被剥后缀
        assert!(!needs_qwen_effort_fix(AdapterKind::Aliyun, "qwen-plus"));
    }

    #[test]
    fn effort_suffix_detection() {
        for s in [
            "a-max",
            "a-high",
            "a-low",
            "a-xhigh",
            "a-minimal",
            "a-zero",
            "a-none",
        ] {
            assert!(ends_with_effort_suffix(s), "{s}");
        }
        for s in ["qwen-plus", "deepseek-chat", "gpt-4o"] {
            assert!(!ends_with_effort_suffix(s), "{s}");
        }
    }

    #[test]
    fn base_url_gets_trailing_slash() {
        assert_eq!(normalize_base_url("https://x/v1"), "https://x/v1/");
        assert_eq!(normalize_base_url("https://x/v1/"), "https://x/v1/");
        // 带 query 时斜杠补在 path 段而非 query 末尾
        assert_eq!(
            normalize_base_url("https://gateway.example/v1?region=west"),
            "https://gateway.example/v1/?region=west"
        );
        assert_eq!(
            normalize_base_url("https://gateway.example/v1/?region=west"),
            "https://gateway.example/v1/?region=west"
        );
    }

    #[test]
    fn cache_identity_reflects_models() {
        let mc = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("deepseek".into()),
                model: "deepseek-chat".into(),
                ..Default::default()
            }),
            vision: Some(ProviderConfig {
                provider: Some("aliyun".into()),
                model: "qwen-vl-max".into(),
                ..Default::default()
            }),
        };
        assert_eq!(
            mc.cache_identity(),
            r#"[["deepseek","deepseek-chat",null],["aliyun","qwen-vl-max",null]]"#
        );
        // 只配文本时视觉段落 null
        let mc2 = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: None,
                model: "gpt-4o".into(),
                ..Default::default()
            }),
            vision: None,
        };
        assert_eq!(mc2.cache_identity(), r#"[[null,"gpt-4o",null],null]"#);

        // 同 provider/model 但不同 base_url 或不同 Basic Auth 路由必须产生不同缓存身份，
        // 且以不可逆 SHA-256 指纹隐藏任意 URL 凭证（含 userinfo 与 Azure ?code=）
        let url_a = "https://tenant-a:secret@a.example.com/v1?code=az-fn-key";
        let ep_a = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some(url_a.into()),
                ..Default::default()
            }),
            vision: None,
        };
        let ep_a_slash = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some("https://tenant-a:secret@a.example.com/v1/?code=az-fn-key".into()),
                ..Default::default()
            }),
            vision: None,
        };
        let ep_a_other_tenant = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some("https://tenant-b:secret@a.example.com/v1?code=az-fn-key".into()),
                ..Default::default()
            }),
            vision: None,
        };
        let ep_b = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some("https://b.example.com/v1/".into()),
                ..Default::default()
            }),
            vision: None,
        };
        assert_eq!(ep_a.cache_identity(), ep_a_slash.cache_identity());
        assert_ne!(ep_a.cache_identity(), ep_a_other_tenant.cache_identity());
        assert_ne!(ep_a.cache_identity(), ep_b.cache_identity());
        assert!(!ep_a.cache_identity().contains("tenant-a"));
        assert!(!ep_a.cache_identity().contains("secret"));
        assert!(!ep_a.cache_identity().contains("az-fn-key"));
        assert!(!ep_a.cache_identity().contains("a.example.com"));

        // 模型名故意拼接 `@ep:<fp>` 与真实带 base_url 的配置绝不碰撞（结构化字段独立编码）
        let fp_a = endpoint_fingerprint(url_a);
        let crafted_model = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: format!("gpt-4o@ep:{fp_a}"),
                base_url: None,
                ..Default::default()
            }),
            vision: None,
        };
        assert_ne!(crafted_model.cache_identity(), ep_a.cache_identity());

        // 全空白 base_url 与省略 base_url 必须区分，防止热缓存误命中默认端点
        let blank_ep = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some("   ".into()),
                ..Default::default()
            }),
            vision: None,
        };
        let default_ep = ModelConfig {
            reasoning: Some(ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: None,
                ..Default::default()
            }),
            vision: None,
        };
        assert_ne!(blank_ep.cache_identity(), default_ep.cache_identity());
    }

    #[test]
    fn chat_request_conversion_covers_roles_and_tools() {
        let messages = vec![
            Message::System {
                content: "sys".into(),
            },
            Message::User {
                content: "u".into(),
            },
            Message::Assistant {
                content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "c1".into(),
                    call_type: "function".into(),
                    function: ToolCallFunction {
                        name: "dismiss".into(),
                        arguments: "{\"reason\":\"x\"}".into(),
                    },
                }]),
            },
            Message::Tool {
                tool_call_id: "c1".into(),
                content: "ok".into(),
            },
        ];
        let tools = json!([{
            "type": "function",
            "function": { "name": "dismiss", "description": "d", "parameters": {"type":"object"} }
        }]);
        let req = to_chat_request(&messages, &tools);
        assert_eq!(req.system.as_deref(), Some("sys"));
        assert_eq!(req.messages.len(), 3); // user + assistant(tool_calls) + tool
        let tools = req.tools.expect("tools present");
        assert_eq!(tools.len(), 1);
    }

    #[test]
    fn tool_call_roundtrips() {
        let ours = ToolCall {
            id: "c9".into(),
            call_type: "function".into(),
            function: ToolCallFunction {
                name: "drop".into(),
                arguments: "{\"id\":3}".into(),
            },
        };
        let g = to_genai_tool_call(&ours);
        assert_eq!(g.call_id, "c9");
        assert_eq!(g.fn_name, "drop");
        assert_eq!(g.fn_arguments, json!({"id": 3}));
        let back = from_genai_tool_call(g);
        assert_eq!(back.function.name, "drop");
        assert_eq!(back.function.arguments, "{\"id\":3}");
    }

    #[test]
    fn empty_tools_omitted() {
        assert!(to_genai_tools(&json!([])).is_none());
        assert!(to_genai_tools(&json!(null)).is_none());
    }

    #[test]
    fn vision_top_k_gated_by_adapter_kind() {
        // Aliyun / Anthropic 支持顶层 top_k=1
        let aliyun = GenaiVision::new(&ProviderConfig {
            provider: Some("aliyun".into()),
            model: "qwen-vl-max".into(),
            ..Default::default()
        })
        .unwrap();
        let eb = aliyun.extra_body.as_ref().unwrap();
        assert_eq!(eb.get("top_k"), Some(&json!(1)));
        assert_eq!(eb.get("model"), Some(&json!("qwen-vl-max")));

        let anthropic = GenaiVision::new(&ProviderConfig {
            provider: Some("anthropic".into()),
            model: "claude-3-5-sonnet-20241022".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            anthropic.extra_body.as_ref().and_then(|v| v.get("top_k")),
            Some(&json!(1))
        );

        // 通过 openai 适配器显式指向 DashScope 兼容端点时，同样保留 top_k=1
        let dashscope_via_openai = GenaiVision::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "qwen-vl-plus".into(),
            base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dashscope_via_openai
                .extra_body
                .as_ref()
                .and_then(|v| v.get("top_k")),
            Some(&json!(1))
        );
        // 通过自定义反代域名代理 DashScope（含不透明模型别名，哪怕用 groq/openai 等兼容适配器）时，保留 top_k=1；
        // 若实际后端为严格 OpenAI 协议拒收 top_k，会在 400/422 后自动回落。
        for proxy_provider in ["openai", "groq", "deepseek", "xai"] {
            let proxy_alias = GenaiVision::new(&ProviderConfig {
                provider: Some(proxy_provider.into()),
                model: "corp-vl-alias".into(),
                base_url: Some("https://llm-proxy.internal/v1".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                proxy_alias.extra_body.as_ref().and_then(|v| v.get("top_k")),
                Some(&json!(1)),
                "{proxy_provider} 指向自定义非严格代理应保留 top_k=1"
            );
            assert!(proxy_alias.extra_body_no_top_k.is_none());
            assert!(proxy_alias.uses_top_k());
        }

        // 回落去掉 top_k 时仍保留 Qwen `-max` 绕过字段
        let qwen_max_proxy = GenaiVision::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "qwen-vl-max".into(),
            base_url: Some("https://llm-proxy.internal/v1".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            qwen_max_proxy
                .extra_body
                .as_ref()
                .and_then(|v| v.get("top_k")),
            Some(&json!(1))
        );
        let no_top_k = qwen_max_proxy.extra_body_no_top_k.as_ref().unwrap();
        assert!(no_top_k.get("top_k").is_none());
        assert_eq!(no_top_k.get("model"), Some(&json!("qwen-vl-max")));

        let aliyun_proxy_alias = GenaiVision::new(&ProviderConfig {
            provider: Some("aliyun".into()),
            model: "corp-vl-alias".into(),
            base_url: Some("https://llm-proxy.internal/v1".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            aliyun_proxy_alias
                .extra_body
                .as_ref()
                .and_then(|v| v.get("top_k")),
            Some(&json!(1))
        );
        // 省略 provider 走 OpenRouter / Atlas Cloud 命名空间路由时也保留 top_k=1
        for ns_model in [
            "open_router::qwen/qwen3-vl-32b-instruct",
            "atlascloud::qwen/qwen2.5-vl-72b-instruct",
        ] {
            let v = GenaiVision::new(&ProviderConfig {
                provider: None,
                model: ns_model.into(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                v.extra_body.as_ref().and_then(|val| val.get("top_k")),
                Some(&json!(1)),
                "{ns_model} 应保留 top_k=1"
            );
        }
        // genai_1:: 命名空间自定义适配器无论通过显式 base_url 还是未设端点（如由 GENAI_1_ENDPOINT 提供），
        // 只要不是已知严格 OpenAI 官方域名均保留 top_k=1（纯函数校验，不依赖宿主环境中的 GENAI_1_ENDPOINT）
        let custom_ns_alias = GenaiVision::new(&ProviderConfig {
            provider: None,
            model: "genai_1::corp-vl-alias".into(),
            base_url: Some("https://dashscope-proxy.internal/v1".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            custom_ns_alias
                .extra_body
                .as_ref()
                .and_then(|v| v.get("top_k")),
            Some(&json!(1))
        );
        assert!(supports_top_k(AdapterKind::Custom(1), None));
        assert!(supports_top_k(
            AdapterKind::Custom(1),
            Some("https://dashscope-proxy.internal/v1/")
        ));
        assert!(!supports_top_k(
            AdapterKind::Custom(1),
            Some("https://api.openai.com/v1/")
        ));
        assert!(is_dashscope_endpoint(
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
        ));
        assert!(is_dashscope_endpoint(
            "https://cn-hongkong.dashscope.aliyuncs.com/compatible-mode/v1"
        ));
        assert!(is_dashscope_endpoint(
            "https://ws-abc.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1"
        ));
        assert!(!is_dashscope_endpoint("https://api.openai.com/v1"));
        assert!(!is_dashscope_endpoint(
            "https://oss-cn-hangzhou.aliyuncs.com/v1"
        ));
        assert!(!is_dashscope_endpoint(
            "https://dashscope.aliyuncs.com.evil.com/v1"
        ));
        assert!(!is_dashscope_endpoint(
            "https://maas.aliyuncs.com.evil.com/v1"
        ));

        // 显式指向 OpenAI / Azure OpenAI / MiniMax 等严格 OpenAI schema 官方端点时直接跳过 top_k
        for strict_url in [
            "https://api.openai.com/v1",
            "https://corp.openai.azure.com/openai/deployments/gpt-4o",
            "https://corp.cognitiveservices.azure.com/openai/v1",
            "https://api.minimaxi.com/v1",
        ] {
            let v = GenaiVision::new(&ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some(strict_url.into()),
                ..Default::default()
            })
            .unwrap();
            assert!(
                v.extra_body.is_none(),
                "{strict_url} 不应携带顶层 top_k，实得 {:?}",
                v.extra_body
            );
        }

        // OpenAI / Groq / xAI / DeepSeek / Gemini / Ollama 默认端点不透传顶层 top_k
        for (provider, model) in [
            ("openai", "gpt-4o"),
            ("groq", "llama-3.2-11b-vision-preview"),
            ("xai", "grok-2-vision"),
            ("deepseek", "deepseek-chat"),
            ("gemini", "gemini-2.0-flash"),
            ("ollama", "llava"),
        ] {
            let v = GenaiVision::new(&ProviderConfig {
                provider: Some(provider.into()),
                model: model.into(),
                ..Default::default()
            })
            .unwrap();
            assert!(
                v.extra_body.is_none(),
                "{provider}/{model} 不应携带顶层 top_k，实得 {:?}",
                v.extra_body
            );
        }

        // is_top_k_rejected_error 仅识别 400/422 明确拒收 top_k 的错误，绝不被无关 422 回显的请求体误导
        let model = ModelIden::new(AdapterKind::OpenAI, ModelName::from("gpt-4o"));
        let make_status = |status: reqwest::StatusCode, body: &str| genai::Error::WebModelCall {
            model_iden: model.clone(),
            webc_error: genai::webc::Error::ResponseFailedStatus {
                status,
                body: body.into(),
                headers: Box::new(reqwest::header::HeaderMap::new()),
            },
        };
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"Unrecognized request argument supplied: top_k","param":"top_k"}}"#
        )));
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            "Unrecognized request argument supplied: top_k"
        )));
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"detail":[{"type":"extra_forbidden","loc":["body","top_k"],"msg":"Extra inputs are not permitted","input":1}]}"#
        )));
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "Extra inputs are not permitted: TOP_K"
        )));
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            "Additional properties are not allowed ('top_k' was unexpected)"
        )));
        assert!(is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"1 validation error for ChatCompletionRequest\ntop_k\n  Extra inputs are not permitted [type=extra_forbidden]"}}"#
        )));
        // 无关 422（缺 max_tokens）回显整份请求体含 `"top_k": 1` 时，绝不误判为拒收 top_k
        assert!(!is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"detail":[{"type":"missing","loc":["body","max_tokens"],"msg":"Field required","input":{"model":"gpt-4o","top_k":1}}]}"#
        )));
        assert!(!is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"param":"max_tokens","message":"Missing max_tokens in {\"model\":\"gpt-4o\",\"top_k\":1}"}}"#
        )));
        assert!(!is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            r#"Validation error: missing max_tokens in request {"model":"gpt-4o","top_k":1}"#
        )));
        assert!(!is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::BAD_REQUEST,
            "Invalid JSON payload"
        )));
        assert!(!is_top_k_rejected_error(&make_status(
            reqwest::StatusCode::UNAUTHORIZED,
            "Unknown parameter: top_k"
        )));
    }

    #[test]
    fn provider_config_supports_base_url_alias_and_denies_unknown_fields() {
        // 同时兼容 camelCase baseUrl 与 snake_case base_url
        let c1: ModelConfig = serde_json::from_value(json!({
            "reasoning": { "provider": "openai", "model": "gpt-4o", "baseUrl": "https://x/v1" }
        }))
        .unwrap();
        assert_eq!(
            c1.reasoning.as_ref().unwrap().base_url.as_deref(),
            Some("https://x/v1")
        );

        let c2: ModelConfig = serde_json::from_value(json!({
            "vision": { "provider": "openai", "model": "gpt-4o", "base_url": "https://y/v1" }
        }))
        .unwrap();
        assert_eq!(
            c2.vision.as_ref().unwrap().base_url.as_deref(),
            Some("https://y/v1")
        );

        // 拼写错误字段直接拒绝（避免静默忽略 apiKey / chat）
        assert!(
            serde_json::from_value::<ModelConfig>(json!({
                "reasoning": { "model": "gpt-4o", "apiKey": "sk-test" }
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ModelConfig>(json!({
                "chat": { "model": "gpt-4o" }
            }))
            .is_err()
        );

        // 空白 model / base_url 构造期即拒绝
        assert!(
            GenaiChat::new(&ProviderConfig {
                provider: Some("openai".into()),
                model: "   ".into(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            GenaiChat::new(&ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                base_url: Some("  ".into()),
                ..Default::default()
            })
            .is_err()
        );
        // 非 OpenAI /chat/completions 适配器（Anthropic / Gemini / Ollama 等）拒绝带 query 的 base_url，
        // 但保留仅含 userinfo（Basic Auth）的私有网关配置，并继续走原生适配器（不转走 /chat/completions）。
        assert!(
            GenaiChat::new(&ProviderConfig {
                provider: Some("anthropic".into()),
                model: "claude-3-5-sonnet-20241022".into(),
                base_url: Some("https://gateway.example/v1?region=west".into()),
                ..Default::default()
            })
            .is_err()
        );
        let anthropic_basic = GenaiChat::new(&ProviderConfig {
            provider: Some("anthropic".into()),
            model: "claude-3-5-sonnet-20241022".into(),
            key: Some("sk-ant".into()),
            base_url: Some("https://user:secret@anthropic-gw.example/v1".into()),
        })
        .expect("native adapter 应保留仅含 userinfo 的 Basic Auth 网关");
        assert!(anthropic_basic.direct_openai_url.is_none());
        assert!(anthropic_basic.redact_error_body);

        // OpenAIResp（省略 provider 时的 GPT-5 Responses 端点）带 query 时直连 `/responses`（不切 `/chat/completions`，也不走 genai::webc 裸日志）
        let resp_gw = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "gpt-5-mini-high".into(),
            base_url: Some("https://gateway.example/v1/?route=tenant".into()),
            ..Default::default()
        })
        .expect("OpenAIResp 应保留带 query 的网关 URL");
        assert_eq!(
            resp_gw.direct_openai_url.as_ref().map(|u| u.as_str()),
            Some("https://gateway.example/v1/responses?route=tenant")
        );
        assert!(resp_gw.redact_error_body);
        let resp_chat_payload = resp_gw.build_direct_chat_payload(
            &[
                Message::System {
                    content: "sys".into(),
                },
                Message::User {
                    content: "hi".into(),
                },
            ],
            &json!([{
                "type": "function",
                "function": { "name": "dismiss", "description": "d", "parameters": {"type":"object"} }
            }]),
        );
        assert_eq!(resp_chat_payload["model"], json!("gpt-5-mini"));
        assert_eq!(resp_chat_payload["instructions"], json!("sys"));
        assert_eq!(resp_chat_payload["reasoning"]["effort"], json!("high"));
        assert!(resp_chat_payload.get("temperature").is_none());
        assert_eq!(resp_chat_payload["tools"][0]["name"], json!("dismiss"));
        assert_eq!(resp_chat_payload["tools"][0]["strict"], json!(false));
        assert_eq!(
            resp_chat_payload["include"],
            json!(["reasoning.encrypted_content"])
        );

        // 无状态 Responses 多轮工具跟进：按「会话前缀 + 回合」隔离保存规范化后的 `output` 数组
        //（保留前置/交错 message 与尾随 reasoning 顺序；规范化省略 call_id / 对象 arguments；
        // 不同并发会话即使上游复用相同 call_id 也绝不串台）。
        let conv_a_prefix = vec![Message::User {
            content: "inspect suspect A".into(),
        }];
        let conv_b_prefix = vec![Message::User {
            content: "inspect suspect B".into(),
        }];
        let parsed_a = parse_openai_direct_responses(&json!({
            "status": "completed",
            "output": [
                { "type": "reasoning", "id": "rs_a1", "encrypted_content": "enc_a1", "summary": [] },
                { "type": "function_call", "id": "fc_reused", "name": "dismiss", "arguments": { "reason": "a" } },
                { "type": "message", "id": "msg_a", "role": "assistant", "content": [{ "type": "output_text", "text": "{\"cell\":\"<think>tag</think>\"}" }] },
                { "type": "reasoning", "id": "rs_a2", "encrypted_content": "enc_a2", "summary": [] }
            ],
            "usage": { "input_tokens": 13, "output_tokens": 5 }
        }))
        .unwrap();
        let parsed_b = parse_openai_direct_responses(&json!({
            "status": "completed",
            "output": [
                { "type": "reasoning", "id": "rs_b1", "encrypted_content": "enc_b1", "summary": [] },
                { "type": "function_call", "id": "fc_reused", "call_id": "fc_reused", "name": "dismiss", "arguments": "{\"reason\":\"b\"}" }
            ],
            "usage": { "input_tokens": 10, "output_tokens": 4 }
        }))
        .unwrap();
        assert_eq!(
            parsed_a.chat.message.content.as_deref(),
            Some("{\"cell\":\"<think>tag</think>\"}")
        );
        assert_eq!(parsed_a.chat.message.tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(parsed_a.chat.usage.prompt_tokens, 13);
        assert_eq!(parsed_a.chat.usage.completion_tokens, 5);
        resp_gw.record_responses_replay(&conv_a_prefix, &parsed_a.chat, parsed_a.replay_output);
        resp_gw.record_responses_replay(&conv_b_prefix, &parsed_b.chat, parsed_b.replay_output);

        let follow_a = resp_gw.build_direct_chat_payload(
            &[
                conv_a_prefix[0].clone(),
                Message::Assistant {
                    content: parsed_a.chat.message.content.clone(),
                    tool_calls: parsed_a.chat.message.tool_calls.clone(),
                },
                Message::Tool {
                    tool_call_id: "fc_reused".into(),
                    content: "tool output A".into(),
                },
            ],
            &json!([{
                "type": "function",
                "function": { "name": "dismiss", "parameters": {"type":"object"} }
            }]),
        );
        let follow_input_a = follow_a["input"].as_array().unwrap();
        assert_eq!(follow_input_a[1]["type"], json!("reasoning"));
        assert_eq!(follow_input_a[1]["id"], json!("rs_a1"));
        assert_eq!(follow_input_a[2]["type"], json!("function_call"));
        assert_eq!(follow_input_a[2]["id"], json!("fc_reused"));
        assert_eq!(follow_input_a[2]["call_id"], json!("fc_reused"));
        assert_eq!(follow_input_a[2]["arguments"], json!("{\"reason\":\"a\"}"));
        assert_eq!(follow_input_a[3]["type"], json!("message"));
        assert_eq!(follow_input_a[3]["id"], json!("msg_a"));
        assert_eq!(follow_input_a[4]["type"], json!("reasoning"));
        assert_eq!(follow_input_a[4]["id"], json!("rs_a2"));
        assert_eq!(follow_input_a[5]["type"], json!("function_call_output"));

        let follow_b = resp_gw.build_direct_chat_payload(
            &[
                conv_b_prefix[0].clone(),
                Message::Assistant {
                    content: parsed_b.chat.message.content.clone(),
                    tool_calls: parsed_b.chat.message.tool_calls.clone(),
                },
                Message::Tool {
                    tool_call_id: "fc_reused".into(),
                    content: "tool output B".into(),
                },
            ],
            &json!([{
                "type": "function",
                "function": { "name": "dismiss", "parameters": {"type":"object"} }
            }]),
        );
        let follow_input_b = follow_b["input"].as_array().unwrap();
        assert_eq!(follow_input_b[1]["id"], json!("rs_b1"));
        assert_eq!(follow_input_b[2]["arguments"], json!("{\"reason\":\"b\"}"));

        // 直连通道缺少必填环境变量 API key 时本地立即报错，绝不无认证发送请求；
        // 显式空 key `""`（纯 query 认证）与 Omlx 允许省略 Authorization 头。
        assert!(
            resolve_direct_bearer(
                &AuthData::from_env("MINERU_REFINE_DEFINITELY_UNSET_API_KEY_TEST"),
                AdapterKind::OpenAI
            )
            .is_err()
        );
        assert_eq!(
            resolve_direct_bearer(&AuthData::from_single(""), AdapterKind::OpenAI).unwrap(),
            None
        );
        assert_eq!(
            resolve_direct_bearer(&AuthData::None, AdapterKind::Omlx).unwrap(),
            None
        );
        assert!(resolve_direct_bearer(&AuthData::None, AdapterKind::OpenAI).is_err());

        // GPT-5.4 关闭推理（gpt-5.4-none）在直连与 genai 两条通道上都保留 temperature: 0.0
        let gpt54_none_resp = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "gpt-5.4-none".into(),
            base_url: Some("https://gateway.example/v1/?route=tenant".into()),
            ..Default::default()
        })
        .unwrap();
        let gpt54_none_payload = gpt54_none_resp.build_direct_chat_payload(&[], &json!([]));
        assert_eq!(gpt54_none_payload["model"], json!("gpt-5.4"));
        assert_eq!(gpt54_none_payload["reasoning"]["effort"], json!("none"));
        assert_eq!(gpt54_none_payload["temperature"], json!(0.0));
        let gpt54_none_opts = chat_options(&gpt54_none_resp.model, &None);
        assert_eq!(gpt54_none_opts.temperature, Some(0.0));

        // GPT-5.5 / GPT-5.6 默认开启推理，省略 temperature；显式 `-none` 关闭推理时保留 temperature: 0.0
        for default_reasoning in ["gpt-5.5", "gpt-5.6"] {
            let c = GenaiChat::new(&ProviderConfig {
                provider: None,
                model: default_reasoning.into(),
                base_url: Some("https://gateway.example/v1/?route=tenant".into()),
                ..Default::default()
            })
            .unwrap();
            let p = c.build_direct_chat_payload(&[], &json!([]));
            assert!(
                p.get("temperature").is_none(),
                "{default_reasoning} 默认开启推理，不应发送 temperature"
            );
            assert!(chat_options(&c.model, &None).temperature.is_none());
        }
        let gpt56_none = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "gpt-5.6-none".into(),
            base_url: Some("https://gateway.example/v1/?route=tenant".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            gpt56_none.build_direct_chat_payload(&[], &json!([]))["temperature"],
            json!(0.0)
        );
        assert_eq!(
            chat_options(&gpt56_none.model, &None).temperature,
            Some(0.0)
        );

        // 直连 Chat Completions 将扁平工具定义规范化为 `{type: "function", function: {...}}`
        let flat_tool_chat = GenaiChat::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "gpt-4o".into(),
            base_url: Some("https://gateway.example/v1?route=a".into()),
            ..Default::default()
        })
        .unwrap();
        let flat_payload = flat_tool_chat.build_direct_chat_payload(
            &[],
            &json!([{ "name": "dismiss", "description": "d", "parameters": {"type": "object"} }]),
        );
        assert_eq!(flat_payload["tools"][0]["type"], json!("function"));
        assert_eq!(
            flat_payload["tools"][0]["function"]["name"],
            json!("dismiss")
        );

        // OpenAI/OpenAIResp 等 Bearer 认证端点拒绝同时在 base_url 传 Basic Auth userinfo 又传 key（防止双 Authorization 头）
        assert!(
            GenaiChat::new(&ProviderConfig {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                key: Some("sk-conflict".into()),
                base_url: Some("https://user:secret@gateway.example/v1".into()),
            })
            .is_err()
        );

        // 显式指定干净 base_url 的 genai_N:: 模型绝不被环境变量 GENAI_N_ENDPOINT 覆盖
        let explicit_custom = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "genai_1::corp-model".into(),
            base_url: Some("https://clean-explicit.internal/v1".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(explicit_custom.has_explicit_base_url);
        assert!(explicit_custom.direct_openai_url.is_none());

        // OpenAI 协议簇支持带 query / userinfo 的 base_url，且自动切到直连 reqwest 通道（绕开 genai::webc 裸响应体日志）
        for (provider, model) in [
            (Some("openai"), "gpt-4o"),
            (None, "open_router::qwen/qwen3-vl-32b-instruct"),
            (None, "fireworks::qwen3-30b-a3b"),
        ] {
            let chat = GenaiChat::new(&ProviderConfig {
                provider: provider.map(str::to_string),
                model: model.into(),
                base_url: Some("https://tenant:secret@gateway.example/v1?region=west".into()),
                ..Default::default()
            })
            .unwrap_or_else(|e| {
                panic!("期望 {provider:?}/{model} 支持带 query/userinfo 的 base_url: {e}")
            });
            assert!(chat.direct_openai_url.is_some());
            assert!(chat.redact_error_body);
        }

        // 直连通道保留厂商模型 ID 归一化（Fireworks 短名补全）、推理后缀（含 omlx）与 Qwen 字面量保护、GPT-5 max_completion_tokens
        let fw_chat = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "fireworks::qwen3-30b-a3b".into(),
            base_url: Some("https://fw-gw.example/v1?region=us".into()),
            ..Default::default()
        })
        .unwrap();
        let fw_payload = fw_chat.build_direct_chat_payload(&[], &json!([]));
        assert_eq!(
            fw_payload["model"],
            json!("accounts/fireworks/models/qwen3-30b-a3b")
        );
        assert_eq!(fw_payload["max_tokens"], json!(512_000));

        let omlx_chat = GenaiChat::new(&ProviderConfig {
            provider: None,
            model: "omlx::my-model-high".into(),
            base_url: Some("https://omlx-gw.internal/v1?tenant=a".into()),
            ..Default::default()
        })
        .unwrap();
        let omlx_payload = omlx_chat.build_direct_chat_payload(&[], &json!([]));
        assert_eq!(omlx_payload["model"], json!("my-model"));
        assert_eq!(omlx_payload["reasoning_effort"], json!("high"));
        assert_eq!(
            omlx_payload["chat_template_kwargs"]["reasoning_effort"],
            json!("high")
        );

        let qwen_max_vision = GenaiVision::new(&ProviderConfig {
            provider: Some("aliyun".into()),
            model: "qwen-vl-max".into(),
            base_url: Some("https://proxy.internal/v1?tenant=a".into()),
            ..Default::default()
        })
        .unwrap();
        let qwen_payload = qwen_max_vision.build_direct_vision_payload("p", &[], Some(4096), true);
        assert_eq!(qwen_payload["model"], json!("qwen-vl-max"));
        assert!(qwen_payload.get("reasoning_effort").is_none());

        let gpt5_vision = GenaiVision::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "gpt-5-mini-high".into(),
            base_url: Some("https://gw.example/v1?api-version=2025-01-01".into()),
            ..Default::default()
        })
        .unwrap();
        let gpt5_payload = gpt5_vision.build_direct_vision_payload("p", &[], Some(4096), false);
        assert_eq!(gpt5_payload["model"], json!("gpt-5-mini"));
        assert_eq!(gpt5_payload["reasoning_effort"], json!("high"));
        assert_eq!(gpt5_payload["max_completion_tokens"], json!(4096));
        assert!(gpt5_payload.get("max_tokens").is_none());
        assert!(
            gpt5_payload.get("temperature").is_none(),
            "GPT-5/o 系列推理模型不得发送 temperature: 0.0"
        );
        let gpt5_chat = GenaiChat::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "gpt-5-mini".into(),
            base_url: Some("https://gw.example/v1?api-version=2025-01-01".into()),
            ..Default::default()
        })
        .unwrap();
        let gpt5_chat_payload = gpt5_chat.build_direct_chat_payload(&[], &json!([]));
        assert!(gpt5_chat_payload.get("temperature").is_none());

        let gpt4o_vision = GenaiVision::new(&ProviderConfig {
            provider: Some("openai".into()),
            model: "gpt-4o".into(),
            base_url: Some("https://gw.example/v1?api-version=2025-01-01".into()),
            ..Default::default()
        })
        .unwrap();
        let gpt4o_payload = gpt4o_vision.build_direct_vision_payload("p", &[], Some(4096), false);
        assert_eq!(gpt4o_payload["max_tokens"], json!(4096));
        assert_eq!(gpt4o_payload["temperature"], json!(0.0));
        assert!(gpt4o_payload.get("max_completion_tokens").is_none());

        // 直连 OpenAI 辅助函数：URL 拼装保留 query 与 userinfo，任意位置剥离 <think>，xAI 计入 reasoning_tokens，非法 tool_calls 报错
        let direct_url =
            openai_chat_completions_url("https://user:pass@gw.example/v1?code=az-fn-key").unwrap();
        assert_eq!(
            direct_url.as_str(),
            "https://user:pass@gw.example/v1/chat/completions?code=az-fn-key"
        );
        let parsed = parse_openai_direct_chat(
            &json!({
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "content": "Preamble: <think>{\"verdict\":\"split\"}</think>\n{\"verdict\":\"merge\",\"reason\":\"literal <think>tag</think>\"}",
                        "tool_calls": [{
                            "id": "tc1",
                            "function": { "name": "dismiss", "arguments": { "reason": "ok" } }
                        }]
                    }
                }],
                "usage": {
                    "prompt_tokens": 11,
                    "completion_tokens": 7,
                    "completion_tokens_details": { "reasoning_tokens": 19 }
                }
            }),
            AdapterKind::Xai,
        )
        .unwrap();
        assert_eq!(
            parsed.message.content.as_deref(),
            Some("Preamble: {\"verdict\":\"merge\",\"reason\":\"literal <think>tag</think>\"}")
        );
        // reasoning_content 为 null 但 reasoning 字段为字符串（哪怕空串 `""`）时，不得剥离正文中的字面 `<think>` 标签
        for reasoning_val in ["separate chain", ""] {
            let separate_reasoning = parse_openai_direct_chat(
                &json!({
                    "choices": [{
                        "message": {
                            "reasoning_content": null,
                            "reasoning": reasoning_val,
                            "content": "{\"cell\":\"<think>keep me</think>\"}"
                        }
                    }]
                }),
                AdapterKind::OpenAI,
            )
            .unwrap();
            assert_eq!(
                separate_reasoning.message.content.as_deref(),
                Some("{\"cell\":\"<think>keep me</think>\"}"),
                "reasoning={reasoning_val:?} 时应视为独立推理字段并保留正文"
            );
        }
        let tcs = parsed.message.tool_calls.as_ref().unwrap();
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0].call_type, "function");
        assert_eq!(tcs[0].function.name, "dismiss");
        assert_eq!(tcs[0].function.arguments, r#"{"reason":"ok"}"#);
        assert_eq!(parsed.usage.prompt_tokens, 11);
        assert_eq!(parsed.usage.completion_tokens, 26); // 7 + 19 reasoning_tokens on xAI

        // 非法 tool_calls（非数组或缺少 function.name）必须返回脱敏解析错误，绝不静默丢弃成无工具调用
        assert!(
            parse_openai_direct_chat(
                &json!({ "choices": [{ "message": { "tool_calls": "bad" } }] }),
                AdapterKind::OpenAI
            )
            .is_err()
        );
        assert!(
            parse_openai_direct_chat(
                &json!({ "choices": [{ "message": { "tool_calls": [{ "id": "tc1", "function": {} }] } }] }),
                AdapterKind::OpenAI
            )
            .is_err()
        );
    }

    #[test]
    fn transient_error_classification_uses_structured_status() {
        let model = ModelIden::new(AdapterKind::OpenAI, ModelName::from("gpt-4o"));
        // 403 哪怕响应体含 "Connection denied" / "timeout" 也绝不重试
        let err_403 = genai::Error::WebModelCall {
            model_iden: model.clone(),
            webc_error: genai::webc::Error::ResponseFailedStatus {
                status: reqwest::StatusCode::FORBIDDEN,
                body: "Connection denied by policy (timeout)".into(),
                headers: Box::new(reqwest::header::HeaderMap::new()),
            },
        };
        assert!(!is_transient_error(&err_403));

        // 408 / 429 / 500 / 502 / 503 / 504 重试
        for code in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            reqwest::StatusCode::GATEWAY_TIMEOUT,
        ] {
            let err = genai::Error::WebModelCall {
                model_iden: model.clone(),
                webc_error: genai::webc::Error::ResponseFailedStatus {
                    status: code,
                    body: String::new(),
                    headers: Box::new(reqwest::header::HeaderMap::new()),
                },
            };
            assert!(is_transient_error(&err), "status {code} 应判瞬态");
        }

        // HttpError 400 不重试，503 重试
        assert!(!is_transient_error(&genai::Error::HttpError {
            status: reqwest::StatusCode::BAD_REQUEST,
            canonical_reason: "Bad Request".into(),
            body: "503 in body".into(),
        }));
        assert!(is_transient_error(&genai::Error::HttpError {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
            canonical_reason: "Service Unavailable".into(),
            body: String::new(),
        }));

        // JSON 解析失败不重试
        assert!(!is_transient_error(&genai::Error::WebModelCall {
            model_iden: model,
            webc_error: genai::webc::Error::ResponseFailedInvalidJson {
                body: "timeout".into(),
                cause: "eof".into(),
            },
        }));

        // 永久性 TLS 证书校验失败（经 io::Error 包装的 rustls::Error）识别为非瞬态
        let tls_io = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert!(is_tls_cert_error(&tls_io));
        let reset_io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(!is_tls_cert_error(&reset_io));
    }

    #[tokio::test]
    async fn transient_error_classification_rejects_builder_and_redacts_error_body() {
        let model = ModelIden::new(AdapterKind::OpenAI, ModelName::from("gpt-4o"));
        let _ = crate::llm::http_client();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 构造期 URL 错误（is_builder）不重试（无 socket / 无网络）
        let builder_err = client.get("://not-a-valid-url").send().await.unwrap_err();
        assert!(!is_transient_error(&genai::Error::WebModelCall {
            model_iden: model.clone(),
            webc_error: genai::webc::Error::Reqwest(builder_err),
        }));

        // sanitize_url_for_log 剥离 userinfo、query 与 fragment
        let raw_url =
            reqwest::Url::parse("https://user:s3cr3t@gw.example/v1/chat/completions?code=az-key#f")
                .unwrap();
        let safe = sanitize_url_for_log(&raw_url);
        assert_eq!(safe, "https://gw.example/v1/chat/completions");

        // base_url 含凭证/query 时，非 2xx 响应体与由响应派生的解析错误（如 ChatResponseGeneration.cause）均不得泄露凭证
        let err_status = genai::Error::WebModelCall {
            model_iden: model.clone(),
            webc_error: genai::webc::Error::ResponseFailedStatus {
                status: reqwest::StatusCode::BAD_GATEWAY,
                body: "upstream error for https://gw.example/v1?code=az-fn-secret".into(),
                headers: Box::new(reqwest::header::HeaderMap::new()),
            },
        };
        let redacted = format_genai_error(err_status, true);
        assert!(
            !redacted.contains("az-fn-secret"),
            "启用响应体脱敏时不得泄露 query 凭证: {redacted}"
        );
        assert!(redacted.contains("502"), "应保留 HTTP 状态码: {redacted}");

        let err_parse = genai::Error::ChatResponseGeneration {
            model_iden: model,
            request_payload: Box::new(json!({})),
            response_body: Box::new(json!({"error": "https://gw.example/v1?code=az-fn-secret"})),
            cause: "invalid type: string \"https://gw.example/v1?code=az-fn-secret\", expected map"
                .into(),
        };
        let redacted_parse = format_genai_error(err_parse, true);
        assert!(
            !redacted_parse.contains("az-fn-secret"),
            "响应派生的解析错误不得泄露凭证: {redacted_parse}"
        );

        // 视觉 JSON 解析失败在 redact_body=true 时屏蔽文本预览，防止回显带凭证的诊断 URL
        let v_redacted = vision_parse_error(
            "视觉裁决回复不是合法裁决 JSON",
            "bad response echoing https://gw.example/v1?code=az-fn-secret",
            true,
        )
        .to_string();
        assert!(!v_redacted.contains("az-fn-secret"), "{v_redacted}");
        let v_plain =
            vision_parse_error("视觉裁决回复不是合法裁决 JSON", "not json", false).to_string();
        assert!(v_plain.contains("not json"), "{v_plain}");

        // 损坏 gzip 流（InvalidData 及缺少尾部校验的裸 UnexpectedEof）不判瞬态；
        // 明确网络断连（ConnectionReset 或内嵌传输错误的 UnexpectedEof）判瞬态
        let bad_gzip = std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid gzip header");
        assert!(!is_transient_decode_node(&bad_gzip));
        let truncated_gzip = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "early eof");
        assert!(!is_transient_decode_node(&truncated_gzip));
        let bad_json = serde_json::from_str::<Value>("{bad").unwrap_err();
        assert!(!is_transient_decode_node(&bad_json));
        let wrapped_eof = std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "peer reset"),
        );
        assert!(is_transient_decode_node(&wrapped_eof));
        let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(is_transient_decode_node(&reset));
    }

    #[tokio::test]
    #[ignore = "需本地回环 socket，受限沙箱下跳过；手动跑 --ignored"]
    async fn transient_error_classification_live_loopback_transport() {
        let model = ModelIden::new(AdapterKind::OpenAI, ModelName::from("gpt-4o"));
        let _ = crate::llm::http_client();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 连接拒绝（真实传输层失败）判瞬态重试，且错误文案必须剥离 URL 中的凭证
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let conn_err = client
            .get(format!(
                "http://user:s3cr3t@{addr}/v1/chat/completions?code=az-fn-key"
            ))
            .send()
            .await
            .unwrap_err();
        let wrapped = genai::Error::WebModelCall {
            model_iden: model.clone(),
            webc_error: genai::webc::Error::Reqwest(conn_err),
        };
        assert!(is_transient_error(&wrapped));
        let formatted = format_genai_error(wrapped, true);
        assert!(!formatted.contains("s3cr3t"), "不得泄露密码: {formatted}");
        assert!(
            !formatted.contains("az-fn-key"),
            "不得泄露 query: {formatted}"
        );
        assert!(
            formatted.contains("/v1/chat/completions"),
            "应保留脱敏路径便于排错: {formatted}"
        );

        // 响应头已返回但响应体中途断连（reqwest 0.12 归类为 is_decode）也应判瞬态重试
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let trunc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trunc_addr = trunc_listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = trunc_listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"partial",
                )
                .await;
            // 直接关闭连接制造响应体截断
        });
        let resp = client
            .get(format!("http://{trunc_addr}/v1/chat/completions"))
            .send()
            .await
            .unwrap();
        let body_err = resp.text().await.unwrap_err();
        srv.await.unwrap();
        assert!(is_transient_error(&genai::Error::WebModelCall {
            model_iden: model,
            webc_error: genai::webc::Error::Reqwest(body_err),
        }));
    }

    #[tokio::test]
    async fn conflicting_basic_auth_and_key_rejected_even_on_warm_cache() {
        let sha = "warm-cache-auth-conflict-test";
        let valid_opts = crate::refine::RefineOptions {
            sha256: Some(sha.into()),
            model_config: Some(ModelConfig {
                reasoning: Some(ProviderConfig {
                    provider: Some("openai".into()),
                    model: "gpt-4o".into(),
                    key: None,
                    base_url: Some("https://user:secret@gw.example/v1".into()),
                }),
                vision: None,
            }),
            ..Default::default()
        };
        let ok = crate::refine::refine(vec![], valid_opts).await;
        assert!(
            !ok.report.fail_open,
            "合法无 key 的 Basic Auth 配置应通过并入缓存"
        );

        let conflicting_opts = crate::refine::RefineOptions {
            sha256: Some(sha.into()),
            model_config: Some(ModelConfig {
                reasoning: Some(ProviderConfig {
                    provider: Some("openai".into()),
                    model: "gpt-4o".into(),
                    key: Some("sk-conflict".into()),
                    base_url: Some("https://user:secret@gw.example/v1".into()),
                }),
                vision: None,
            }),
            ..Default::default()
        };
        let bad = crate::refine::refine(vec![], conflicting_opts).await;
        assert!(
            bad.report.fail_open,
            "热缓存下同时传 Basic Auth 与 key 仍必须 fail-open 拒绝，绝不误命中无 key 缓存"
        );
    }

    #[test]
    fn image_part_uses_detected_mime() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00";
        let part = image_part(png);
        let debug = format!("{part:?}");
        assert!(
            debug.contains("image/png"),
            "PNG 应识别为 image/png，实得: {debug}"
        );
    }
}
