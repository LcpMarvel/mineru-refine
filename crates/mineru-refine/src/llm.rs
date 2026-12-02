// LLM 接入层：裸 API（无 SDK），trait 注入（测试 mock 不打网络）。
// - DeepSeek：文本裁决主力（thinking disabled / tool_choice required / temperature 0）
// - Qwen-VL：split_table 视觉裁决（DashScope OpenAI 兼容端点）

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ── 消息 / 工具调用模型（OpenAI 兼容） ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ToolCallFunction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallFunction {
    pub name: String,
    /// arguments 是 JSON 字符串
    pub arguments: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<ToolCall>>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

/// 从 JSON `Value` 提取非负整数计数：
/// 除原生 `u64` 外，也兼容 napi-rs 把 `>= 2^32` 的 JS 安全整数转为整数值 `f64`（如 `4294967296.0`）的桥接表示，
/// 仍严格拒绝小数（`1.5`）、负数、超过 JS `Number.MAX_SAFE_INTEGER` 的浮点以及 `null`/字符串/布尔值。
fn json_value_as_u64(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    let f = v.as_f64()?;
    const MAX_SAFE_INT_F64: f64 = ((1u64 << 53) - 1) as f64;
    if f.is_finite() && (0.0..=MAX_SAFE_INT_F64).contains(&f) && f.fract() == 0.0 {
        Some(f as u64)
    } else {
        None
    }
}

/// JSON/JS 回调侧的 `Usage` 线格式：严格要求 JSON 对象（拒绝数组/标量）；
/// 同时接受 snake_case 与 camelCase 键名；规范 snake_case 出现时严格校验为非负整数
/// （显式 `null`/非法类型直接报错，不回退到 camelCase），规范键缺失时才以 camelCase 尽力兜底。
#[derive(Clone, Copy, Debug, Default)]
pub struct UsageDto(pub Usage);

impl<'de> Deserialize<'de> for UsageDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UsageVisitor;

        impl<'de> serde::de::Visitor<'de> for UsageVisitor {
            type Value = UsageDto;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a usage JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut prompt_tokens: Option<u64> = None;
                let mut prompt_tokens_camel: Option<u64> = None;
                let mut completion_tokens: Option<u64> = None;
                let mut completion_tokens_camel: Option<u64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "prompt_tokens" => {
                            if prompt_tokens.is_some() {
                                return Err(serde::de::Error::duplicate_field("prompt_tokens"));
                            }
                            let v: Value = map.next_value()?;
                            prompt_tokens = Some(json_value_as_u64(&v).ok_or_else(|| {
                                serde::de::Error::custom("prompt_tokens 必须是非负整数")
                            })?);
                        }
                        "promptTokens" => {
                            let v: Value = map.next_value()?;
                            prompt_tokens_camel = json_value_as_u64(&v);
                        }
                        "completion_tokens" => {
                            if completion_tokens.is_some() {
                                return Err(serde::de::Error::duplicate_field("completion_tokens"));
                            }
                            let v: Value = map.next_value()?;
                            completion_tokens = Some(json_value_as_u64(&v).ok_or_else(|| {
                                serde::de::Error::custom("completion_tokens 必须是非负整数")
                            })?);
                        }
                        "completionTokens" => {
                            let v: Value = map.next_value()?;
                            completion_tokens_camel = json_value_as_u64(&v);
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                Ok(UsageDto(Usage {
                    prompt_tokens: prompt_tokens.or(prompt_tokens_camel).unwrap_or(0),
                    completion_tokens: completion_tokens.or(completion_tokens_camel).unwrap_or(0),
                }))
            }
        }

        deserializer.deserialize_map(UsageVisitor)
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AssistantMessage {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, alias = "toolCalls")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Clone, Debug)]
pub struct ChatResult {
    pub message: AssistantMessage,
    pub finish_reason: String,
    pub usage: Usage,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LlmError(pub String);

/// 文本 LLM 裁决客户端（依赖注入，测试用 mock）。
#[async_trait]
pub trait ChatClient: Send + Sync {
    async fn chat(&self, messages: &[Message], tools: &Value) -> Result<ChatResult, LlmError>;
}

/// split_table 视觉裁决结果。
#[derive(Clone, Debug)]
pub struct SplitTableVerdict {
    /// "merge" 或 "dismiss"
    pub merge: bool,
    pub reason: String,
    pub usage: Usage,
}

/// 乱码表视觉重转写：单元格级修正提案。
#[derive(Clone, Debug)]
pub struct TranscribedCell {
    pub row: usize,
    pub col: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct TableTranscription {
    pub cells: Vec<TranscribedCell>,
    /// 结构非法（缺 row/col/text）的提案数——解析期就拒
    pub invalid: u64,
    pub usage: Usage,
}

/// 视觉裁决客户端（依赖注入，测试用 mock）。
#[async_trait]
pub trait VisionClient: Send + Sync {
    async fn judge_split_table(
        &self,
        img_a: &[u8],
        img_b: &[u8],
    ) -> Result<SplitTableVerdict, LlmError>;

    /// 乱码表视觉重转写（rewrite_garbled_tables 层用）。默认不支持——
    /// 只做 split_table 裁决的旧实现/测试 mock 无需关心。
    async fn transcribe_table(
        &self,
        _img: &[u8],
        _cells_render: &str,
    ) -> Result<TableTranscription, LlmError> {
        Err(LlmError("该视觉客户端未实现表格重转写".into()))
    }
}

/// 只读图片访问器：img_path 是 content_list 里的相对路径（如 images/xxx.jpg），取不到回 None。
#[async_trait]
pub trait LoadImage: Send + Sync {
    async fn load(&self, img_path: &str) -> Option<Vec<u8>>;
}

/// 便捷构造：以 base_dir 为根的只读图片访问器（img_path 缺失/越界/读取失败 → None，绝不抛）。
/// 防御路径穿越：拒绝绝对路径、`..` 与越出 base_dir 的符号链接。
pub struct ImageDirLoader {
    base_dir: PathBuf,
}

impl ImageDirLoader {
    pub fn new(base_dir: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            base_dir: base_dir.into(),
        })
    }
}

#[async_trait]
impl LoadImage for ImageDirLoader {
    async fn load(&self, img_path: &str) -> Option<Vec<u8>> {
        use std::path::{Component, Path};

        if img_path.is_empty() || img_path.contains('\0') {
            return None;
        }
        let rel = Path::new(img_path);
        if rel.is_absolute() {
            return None;
        }
        let mut has_normal = false;
        for comp in rel.components() {
            match comp {
                Component::Normal(_) => has_normal = true,
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        if !has_normal {
            return None;
        }

        let canon_base = tokio::fs::canonicalize(&self.base_dir).await.ok()?;
        let canon_path = tokio::fs::canonicalize(canon_base.join(rel)).await.ok()?;
        if !canon_path.starts_with(&canon_base) {
            return None;
        }
        let meta = tokio::fs::metadata(&canon_path).await.ok()?;
        if !meta.is_file() {
            return None;
        }
        tokio::fs::read(&canon_path).await.ok()
    }
}

// ── 共用重试 ──

pub(crate) const MAX_ATTEMPTS: u32 = 3;
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 120;
const MAX_HTTP_TIMEOUT_SECS: u64 = 3600;
const MAX_RETRY_AFTER_SECS: u64 = 30;

fn parse_http_timeout_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.min(MAX_HTTP_TIMEOUT_SECS))
        .unwrap_or(DEFAULT_HTTP_TIMEOUT_SECS)
}

static SHARED_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // 并发竞争下另一线程先装好也是成功，Err 可忽略
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let timeout_secs = parse_http_timeout_secs(
        std::env::var("MINERU_REFINE_HTTP_TIMEOUT_SECS")
            .ok()
            .as_deref(),
    );
    // 禁用自动 Referer：防止自定义网关发生跨源重定向时，把带 query 凭证的 base_url 泄露到 Referer 头。
    // 默认 connect_timeout=10s + timeout=120s（可通过 MINERU_REFINE_HTTP_TIMEOUT_SECS 覆盖），防止上游挂死拖垮批处理。
    reqwest::Client::builder()
        .referer(false)
        .connect_timeout(Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .expect("reqwest Client 构建失败")
});

/// reqwest 用 rustls-no-provider 编译（aws-lc 在 napi 交叉工具链下编不过），
/// 构建 Client 前必须装好进程级 ring provider，否则 reqwest 直接 panic。
/// 全局单例复用连接池与 TLS 会话缓存（`Client::clone()` 仅增量 Arc 引用计数）；
/// genai 适配器（genai_llm.rs）经 `with_reqwest` 共享同一连接池。
pub(crate) fn http_client() -> reqwest::Client {
    SHARED_HTTP_CLIENT.clone()
}

pub(crate) fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

/// 解析 HTTP `Retry-After` 头中的整数秒数（封顶 30 秒，避免上游返回极大值导致任务卡死）。
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let val = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs = val.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)))
}

fn jitter_ms() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % 400
}

async fn backoff(attempt: u32, retry_after: Option<Duration>) {
    let base_ms = attempt as u64 * 1500 + jitter_ms();
    let delay = match retry_after {
        Some(ra) => ra.max(Duration::from_millis(base_ms.min(500))),
        None => Duration::from_millis(base_ms),
    };
    tokio::time::sleep(delay).await;
}

/// 瞬态重试补偿：genai 适配器（genai_llm.rs）复用同一退避节奏（含可选 Retry-After）。
pub(crate) async fn retry_backoff(attempt: u32, retry_after: Option<Duration>) {
    backoff(attempt, retry_after).await;
}

/// 归一化 OpenAI 兼容 `base_url` 并拼接 `chat/completions`（兼容带/不带尾斜杠与 query 参数）。
fn chat_completions_endpoint(raw_base: &str) -> Result<(reqwest::Url, bool), LlmError> {
    let trimmed = raw_base.trim();
    let mut parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| LlmError(format!("base_url 不是合法 URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(LlmError("base_url 必须是带主机的 http/https URL".into()));
    }
    let has_creds =
        parsed.query().is_some() || !parsed.username().is_empty() || parsed.password().is_some();
    parsed.set_fragment(None);
    if !parsed.path().ends_with('/') {
        let p = format!("{}/", parsed.path());
        parsed.set_path(&p);
    }
    let query = parsed.query().map(str::to_owned);
    let mut full = parsed
        .join("chat/completions")
        .map_err(|e| LlmError(format!("拼接 chat/completions 路径失败: {e}")))?;
    full.set_query(query.as_deref());
    Ok((full, has_creds))
}

fn sanitize_reqwest_err(err: reqwest::Error) -> String {
    let safe_url = err.url().map(|u| {
        let mut s = u.clone();
        let _ = s.set_username("");
        let _ = s.set_password(None);
        s.set_query(None);
        s.set_fragment(None);
        s.to_string()
    });
    let stripped = err.without_url();
    match safe_url {
        Some(u) => format!("{stripped} (url: {u})"),
        None => stripped.to_string(),
    }
}

// ── DeepSeek 裸 API 客户端 ──
// 接入约定：thinking disabled / tool_choice required / temperature 0。
// 端点与模型名可经环境变量覆盖，指向任何 OpenAI 兼容、支持 tool-call 的服务（私有化部署）。

const DEEPSEEK_DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEEPSEEK_DEFAULT_MODEL: &str = "deepseek-v4-pro";

/// 实际生效的文本裁决模型名（`DEEPSEEK_MODEL` 覆盖，默认 deepseek-v4-pro）。
/// 进 refine 缓存 key——换模型不能命中旧模型的缓存结果。
pub fn effective_deepseek_model() -> String {
    std::env::var("DEEPSEEK_MODEL").unwrap_or_else(|_| DEEPSEEK_DEFAULT_MODEL.into())
}

pub struct DeepSeekClient {
    key: String,
    endpoint: reqwest::Url,
    redact_error_body: bool,
    model: String,
    http: reqwest::Client,
}

impl DeepSeekClient {
    /// 早抛：缺 key 立即失败，不静默降级（项目约定）。
    /// .env 的 DEEPSEEK_APIKEY 或 RAGENT_DEEPSEEK_APIKEY 均可。
    /// `DEEPSEEK_BASE_URL` / `DEEPSEEK_MODEL` 可指向私有化部署的 OpenAI 兼容端点。
    pub fn from_env() -> Result<Arc<Self>, LlmError> {
        let key = std::env::var("DEEPSEEK_APIKEY")
            .or_else(|_| std::env::var("RAGENT_DEEPSEEK_APIKEY"))
            .map_err(|_| {
                LlmError(
                    "DEEPSEEK_APIKEY / RAGENT_DEEPSEEK_APIKEY 均未设置 — 在 .env 里填一个".into(),
                )
            })?;
        let raw_base = std::env::var("DEEPSEEK_BASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEEPSEEK_DEFAULT_BASE_URL.into());
        let (endpoint, redact_error_body) = chat_completions_endpoint(&raw_base)
            .map_err(|e| LlmError(format!("DEEPSEEK_BASE_URL 非法: {e}")))?;
        Ok(Arc::new(Self {
            key,
            endpoint,
            redact_error_body,
            model: effective_deepseek_model(),
            http: http_client(),
        }))
    }
}

#[derive(Deserialize)]
struct ChatChoice {
    message: AssistantMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[async_trait]
impl ChatClient for DeepSeekClient {
    async fn chat(&self, messages: &[Message], tools: &Value) -> Result<ChatResult, LlmError> {
        let body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "required",
            "temperature": 0, // thinking disabled 下生效
            "thinking": { "type": "disabled" }, // 绕开 reasoning_content 回传的 400 雷
            "stream": false,
        });

        // 瞬态失败重试：并发跑 loop 时偶发 socket 断开 / 429 / 5xx，重试兜掉；4xx 业务错误立刻抛。
        let mut last_err: Option<LlmError> = None;
        let mut next_retry_after: Option<Duration> = None;
        for attempt in 1..=MAX_ATTEMPTS {
            if attempt > 1 {
                backoff(attempt, next_retry_after.take()).await;
            }
            let res = match self
                .http
                .post(self.endpoint.clone())
                .bearer_auth(&self.key)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(LlmError(format!(
                        "DeepSeek 网络错误（第 {attempt}/{MAX_ATTEMPTS} 次）: {}",
                        sanitize_reqwest_err(e)
                    )));
                    continue;
                }
            };

            let status = res.status().as_u16();
            if !res.status().is_success() {
                let retry_after = parse_retry_after(res.headers());
                let text = if self.redact_error_body {
                    "(response details redacted)".to_string()
                } else {
                    res.text().await.unwrap_or_default()
                };
                if retryable_status(status) {
                    next_retry_after = retry_after;
                    last_err = Some(LlmError(format!(
                        "DeepSeek HTTP {status}（第 {attempt}/{MAX_ATTEMPTS} 次）: {}",
                        text.chars().take(300).collect::<String>()
                    )));
                    continue;
                }
                return Err(LlmError(format!("DeepSeek HTTP {status}: {text}")));
            }

            let json: ChatResponse = res.json().await.map_err(|e| {
                LlmError(format!(
                    "DeepSeek 响应解析失败: {}",
                    sanitize_reqwest_err(e)
                ))
            })?;
            let Some(choice) = json.choices.into_iter().next() else {
                return Err(LlmError("DeepSeek 无 choices".into()));
            };
            return Ok(ChatResult {
                message: choice.message,
                finish_reason: choice.finish_reason.unwrap_or_default(),
                usage: json.usage.unwrap_or_default(),
            });
        }
        Err(last_err.unwrap_or_else(|| LlmError("DeepSeek 重试耗尽".into())))
    }
}

// ── Qwen-VL 裸 API 客户端 ──
// DashScope OpenAI 兼容端点，仅做【判定类】视觉裁决——输出是决策（merge/dismiss），
// 不是内容字符，不碰纯削减保真红线。
//
// 确定性约定：DashScope 的 temperature 有效区间是【开区间 (0,2)】，传 0 落在区间外会被
// 静默忽略、回落默认采样（temp 0.8 / top_p 0.8）——这正是 mergeTable 跨运行 100/102 漂移
// 的根因。真正的贪婪开关是 top_k=1（只取最高分 token，softmax 退化成确定性 argmax，温度
// 从此不起作用）。两处 VL 调用都带 top_k=1，把视觉裁决钉成可复现。

const QWEN_DEFAULT_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
const QWEN_DEFAULT_MODEL: &str = "qwen-vl-max";

/// 实际生效的默认视觉裁决模型名（`QWEN_VISION_MODEL` 覆盖，默认 qwen-vl-max）。
/// 进 refine 缓存 key——启用视觉且未显式配置 model_config.vision 时，换视觉模型不能命中旧缓存。
pub fn effective_qwen_vision_model() -> String {
    std::env::var("QWEN_VISION_MODEL").unwrap_or_else(|_| QWEN_DEFAULT_MODEL.into())
}

pub(crate) const QWEN_PROMPT: &str = "图1是 PDF 某页末尾的表格，图2是紧接着的下一页开头的表格。\
判断图2是否是图1这张表被分页拆开的延续部分（看列网格是否同一套、切缝处内容/编号是否接续、图2有无自己独立的表头主题）。\
只输出 JSON：{\"verdict\":\"merge\"|\"dismiss\",\"reason\":\"一句话依据\"}，merge=同一张表的延续，dismiss=两张不同的表。";

pub struct QwenVlClient {
    key: String,
    endpoint: reqwest::Url,
    redact_error_body: bool,
    model: String,
    http: reqwest::Client,
}

impl QwenVlClient {
    /// 缺 key 立即抛（项目约定：早抛，不静默降级——回退由调用方决定）。
    pub fn from_env() -> Result<Arc<Self>, LlmError> {
        let key = std::env::var("QWEN_APIKEY")
            .map_err(|_| LlmError("QWEN_APIKEY 未设置 — 在 .env 里填（视觉裁决需要）".into()))?;
        let raw_base = std::env::var("QWEN_BASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| QWEN_DEFAULT_BASE_URL.into());
        let (endpoint, redact_error_body) = chat_completions_endpoint(&raw_base)
            .map_err(|e| LlmError(format!("QWEN_BASE_URL 非法: {e}")))?;
        Ok(Arc::new(Self {
            key,
            endpoint,
            redact_error_body,
            model: effective_qwen_vision_model(),
            http: http_client(),
        }))
    }
}

/// 按文件头魔数识别图片 MIME 类型（PNG / JPEG / WebP / GIF），未知字节回退 `image/jpeg`。
/// 避免把 PNG/WebP 截图硬标成 `image/jpeg` 导致 Anthropic / Gemini 等视觉接口报 400。
pub(crate) fn detect_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

fn data_url(img: &[u8]) -> String {
    use base64::Engine;
    let mime = detect_image_mime(img);
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(img)
    )
}

impl QwenVlClient {
    /// 共用 POST + 瞬态重试：返回 (回复正文文本, usage)。
    async fn post_with_retry(&self, body: &Value) -> Result<(String, Usage), LlmError> {
        let mut last_err: Option<LlmError> = None;
        let mut next_retry_after: Option<Duration> = None;
        for attempt in 1..=MAX_ATTEMPTS {
            if attempt > 1 {
                backoff(attempt, next_retry_after.take()).await;
            }
            let res = match self
                .http
                .post(self.endpoint.clone())
                .bearer_auth(&self.key)
                .json(body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(LlmError(format!(
                        "Qwen-VL 网络错误（第 {attempt}/{MAX_ATTEMPTS} 次）: {}",
                        sanitize_reqwest_err(e)
                    )));
                    continue;
                }
            };

            let status = res.status().as_u16();
            if !res.status().is_success() {
                let retry_after = parse_retry_after(res.headers());
                let text = if self.redact_error_body {
                    "(response details redacted)".to_string()
                } else {
                    res.text().await.unwrap_or_default()
                };
                if retryable_status(status) {
                    next_retry_after = retry_after;
                    last_err = Some(LlmError(format!(
                        "Qwen-VL HTTP {status}（第 {attempt}/{MAX_ATTEMPTS} 次）: {}",
                        text.chars().take(300).collect::<String>()
                    )));
                    continue;
                }
                return Err(LlmError(format!(
                    "Qwen-VL HTTP {status}: {}",
                    text.chars().take(500).collect::<String>()
                )));
            }

            let json: Value = res.json().await.map_err(|e| {
                LlmError(format!("Qwen-VL 响应解析失败: {}", sanitize_reqwest_err(e)))
            })?;
            let content = json
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let usage = Usage {
                prompt_tokens: json
                    .pointer("/usage/prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                completion_tokens: json
                    .pointer("/usage/completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            };
            return Ok((content, usage));
        }
        Err(last_err.unwrap_or_else(|| LlmError("Qwen-VL 重试耗尽".into())))
    }
}

pub(crate) const QWEN_TRANSCRIBE_PROMPT: &str = "图中是一张表格的截图。下面是 OCR 解析出的同一张表的单元格内容\
（行列编号从 0 起，〈空〉表示空单元格），其中存在较多 OCR 乱码（形近字误认、词语错乱）。\
请对照图片逐单元格校对：内容与图片不符的单元格，按图片上的真实内容重新转写。\
只有列号带 ✎ 标记的单元格允许修正（未标 ✎ 的只作对照，提案也不会被采纳）。\
只输出 JSON：{\"cells\":[{\"row\":行号,\"col\":列号,\"text\":\"图片上的真实内容\"}]}。\
只列需要修正的单元格；在图片里找的是【同一格】的真实内容，对不上位置、看不清的不要猜、不要列；\
数字、百分比、编号一律不要改。";

#[async_trait]
impl VisionClient for QwenVlClient {
    async fn judge_split_table(
        &self,
        img_a: &[u8],
        img_b: &[u8],
    ) -> Result<SplitTableVerdict, LlmError> {
        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0,
            "top_k": 1, // 贪婪解码：钉死视觉裁决，消除跨运行漂移（见本节确定性约定）
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": QWEN_PROMPT },
                    { "type": "image_url", "image_url": { "url": data_url(img_a) } },
                    { "type": "image_url", "image_url": { "url": data_url(img_b) } },
                ],
            }],
        });
        let (content, usage) = self.post_with_retry(&body).await?;
        let Some((verdict, reason)) = extract_verdict_json(&content) else {
            return Err(LlmError(format!(
                "Qwen-VL 回复不是合法裁决 JSON: {}",
                content.chars().take(200).collect::<String>()
            )));
        };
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
        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0,
            "top_k": 1, // 贪婪解码：重转写逐单元格可复现（见本节确定性约定）
            "max_tokens": 4096,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": format!("{QWEN_TRANSCRIBE_PROMPT}\n\n{cells_render}") },
                    { "type": "image_url", "image_url": { "url": data_url(img) } },
                ],
            }],
        });
        let (content, usage) = self.post_with_retry(&body).await?;
        let Some(mut t) = extract_transcription_json(&content) else {
            return Err(LlmError(format!(
                "Qwen-VL 重转写回复不是合法 JSON: {}",
                content.chars().take(200).collect::<String>()
            )));
        };
        t.usage = usage;
        Ok(t)
    }
}

/// 从回复文本中扒出 `{...}` 并过 safe-json-repair 解析裁决。
pub(crate) fn extract_verdict_json(content: &str) -> Option<(String, String)> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    if end < start {
        return None;
    }
    let parsed = parse_json_safe(&content[start..=end])?;
    let verdict = parsed.get("verdict")?.as_str()?;
    if verdict != "merge" && verdict != "dismiss" {
        return None;
    }
    let reason = parsed
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("（未给依据）")
        .to_string();
    Some((verdict.to_string(), reason))
}

/// 从重转写回复中扒出修正列表并解析。兼容两种形态（模型实测会无视 prompt 回裸数组）：
/// `{"cells":[...]}` 对象，或顶层就是 `[...]` 数组。
/// 结构非法的条目计入 invalid（解析期就拒）。
pub(crate) fn extract_transcription_json(content: &str) -> Option<TableTranscription> {
    // 取最早出现的 JSON 起始符，配对各自的收尾符——内容常裹在 ```json 代码块里。
    // 配不到收尾符 = 输出被 max_tokens 截断，整段交给 safe-json-repair 收口
    //（尾部丢失的条目就是漏修，不会误修）。
    let obj_start = content.find('{');
    let arr_start = content.find('[');
    let (start, closer) = match (obj_start, arr_start) {
        (Some(o), Some(a)) if o < a => (o, '}'),
        (Some(o), None) => (o, '}'),
        (_, Some(a)) => (a, ']'),
        (None, None) => return None,
    };
    let span = match content.rfind(closer) {
        Some(end) if end > start => &content[start..=end],
        _ => &content[start..],
    };
    let parsed = parse_json_safe(span)?;
    let arr = match &parsed {
        Value::Array(arr) => arr.clone(),
        obj => obj.get("cells")?.as_array()?.clone(),
    };
    let mut t = TableTranscription::default();
    for v in arr {
        let row = v.get("row").and_then(Value::as_u64);
        let col = v.get("col").and_then(Value::as_u64);
        let text = v.get("text").and_then(Value::as_str);
        match (row, col, text) {
            (Some(row), Some(col), Some(text)) => t.cells.push(TranscribedCell {
                row: row as usize,
                col: col as usize,
                text: text.to_string(),
            }),
            _ => t.invalid += 1,
        }
    }
    Some(t)
}

/// 兜偶发坏 JSON：先 safe-json-repair 修复，再 serde 解析；修不出来回 None。
pub fn parse_json_safe(input: &str) -> Option<Value> {
    let repaired = safe_json_repair::repair(input, &safe_json_repair::Options::default());
    if !repaired.ok {
        return None;
    }
    serde_json::from_str(&repaired.json).ok()
}

// ── FFI 绑定共用 DTO（JS / Python 逃生口回调反序列化）──

/// 区分「字段未出现 (`None`)」与「字段显式为 `null` (`Some(None)`)」或有值 (`Some(Some(T))`)。
fn deserialize_present<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// 严格要求 JSON 对象（拒绝数组按位置元组反序列化与标量）。
fn deserialize_object_only<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectOnlyVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectOnlyVisitor<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectOnlyVisitor(std::marker::PhantomData))
}

/// 仅在回调边界生效的对象限定 DTO，保持核心类型 `ToolCall` / `ToolCallFunction` / `AssistantMessage`
/// 的标准 Serde 行为（兼容 bincode 等位置编码格式）。
#[derive(Debug)]
struct ToolCallFunctionDto {
    name: String,
    arguments: String,
}

impl<'de> Deserialize<'de> for ToolCallFunctionDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            name: String,
            arguments: String,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            name: raw.name,
            arguments: raw.arguments,
        })
    }
}

#[derive(Debug)]
struct ToolCallDto {
    id: String,
    call_type: String,
    function: ToolCallFunctionDto,
}

impl<'de> Deserialize<'de> for ToolCallDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            #[serde(rename = "type")]
            call_type: String,
            function: ToolCallFunctionDto,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            id: raw.id,
            call_type: raw.call_type,
            function: raw.function,
        })
    }
}

impl From<ToolCallDto> for ToolCall {
    fn from(dto: ToolCallDto) -> Self {
        Self {
            id: dto.id,
            call_type: dto.call_type,
            function: ToolCallFunction {
                name: dto.function.name,
                arguments: dto.function.arguments,
            },
        }
    }
}

#[derive(Debug)]
struct AssistantMessageDto {
    content: Option<String>,
    tool_calls: Option<Vec<ToolCallDto>>,
}

impl<'de> Deserialize<'de> for AssistantMessageDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            content: Option<String>,
            #[serde(default, alias = "toolCalls")]
            tool_calls: Option<Vec<ToolCallDto>>,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            content: raw.content,
            tool_calls: raw.tool_calls,
        })
    }
}

impl From<AssistantMessageDto> for AssistantMessage {
    fn from(dto: AssistantMessageDto) -> Self {
        Self {
            content: dto.content,
            tool_calls: dto
                .tool_calls
                .map(|v| v.into_iter().map(ToolCall::from).collect()),
        }
    }
}

/// JSON/JS 侧 chat 回调返回值：同时兼容文档所示的嵌套形态 `{ message: { content?, tool_calls? }, ... }`
/// 与扁平形态 `{ content?, tool_calls?/toolCalls?, finishReason?, usage? }`。
/// 严格要求顶层与嵌套对象均为 JSON 对象（拒绝数组/标量）；若顶层出现任意扁平字段（含显式 `null` 或 `[]`），
/// 整条按扁平形态处理，绝不执行附带诊断用的嵌套 `message.tool_calls`；无扁平字段时若出现 `message`，
/// 则必须为合法对象，绝不把畸形 `{ message: [] }` / `{ message: null }` 静默当成空响应。
#[derive(Debug)]
pub struct ChatReplyDto {
    pub message: Option<Option<Value>>,
    pub content: Option<Option<String>>,
    pub tool_calls: Option<Option<Vec<ToolCall>>>,
    pub finish_reason: String,
    pub usage: Option<UsageDto>,
}

impl<'de> Deserialize<'de> for ChatReplyDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default, deserialize_with = "deserialize_present")]
            message: Option<Option<Value>>,
            #[serde(default, deserialize_with = "deserialize_present")]
            content: Option<Option<String>>,
            #[serde(default, alias = "toolCalls", deserialize_with = "deserialize_present")]
            tool_calls: Option<Option<Vec<ToolCallDto>>>,
            #[serde(default, alias = "finishReason")]
            finish_reason: String,
            #[serde(default)]
            usage: Option<UsageDto>,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            message: raw.message,
            content: raw.content,
            tool_calls: raw
                .tool_calls
                .map(|opt| opt.map(|v| v.into_iter().map(ToolCall::from).collect())),
            finish_reason: raw.finish_reason,
            usage: raw.usage,
        })
    }
}

impl ChatReplyDto {
    pub fn into_chat_result(self) -> Result<ChatResult, LlmError> {
        // 扁平与嵌套二选一、绝不混拼：以字段是否出现在顶层为准（`content: null` /
        // `tool_calls: null` / `tool_calls: []` 都视为显式扁平响应）。
        let has_flat = self.content.is_some() || self.tool_calls.is_some();
        let flat = AssistantMessage {
            content: self.content.flatten(),
            tool_calls: self.tool_calls.flatten(),
        };
        let message = if has_flat {
            flat
        } else if let Some(opt_v) = self.message {
            let Some(v) = opt_v else {
                return Err(LlmError(
                    "chat 回调 message 字段必须是非空 JSON 对象".into(),
                ));
            };
            serde_json::from_value::<AssistantMessageDto>(v)
                .map_err(|e| LlmError(format!("chat 回调 message 字段非法: {e}")))?
                .into()
        } else {
            flat
        };
        Ok(ChatResult {
            message,
            finish_reason: self.finish_reason,
            usage: self.usage.unwrap_or_default().0,
        })
    }
}

/// 视觉拆表裁决回调返回值：`{ verdict: "merge"|"dismiss", reason?, usage? }`（严格要求 JSON 对象）。
#[derive(Debug)]
pub struct VerdictDto {
    pub verdict: String,
    pub reason: String,
    pub usage: Option<UsageDto>,
}

impl<'de> Deserialize<'de> for VerdictDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            verdict: String,
            #[serde(default)]
            reason: String,
            #[serde(default)]
            usage: Option<UsageDto>,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            verdict: raw.verdict,
            reason: raw.reason,
            usage: raw.usage,
        })
    }
}

impl VerdictDto {
    pub fn into_verdict(self) -> Result<SplitTableVerdict, LlmError> {
        if self.verdict != "merge" && self.verdict != "dismiss" {
            return Err(LlmError(format!(
                "verdict 必须是 merge/dismiss: {}",
                self.verdict
            )));
        }
        Ok(SplitTableVerdict {
            merge: self.verdict == "merge",
            reason: self.reason,
            usage: self.usage.unwrap_or_default().0,
        })
    }
}

fn deserialize_usize_compat<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Value::deserialize(deserializer)?;
    let u = json_value_as_u64(&v)
        .ok_or_else(|| serde::de::Error::custom("单元格坐标必须是非负整数"))?;
    usize::try_from(u).map_err(|_| serde::de::Error::custom("单元格坐标超出 usize 范围"))
}

/// 视觉重转写回调单元格条目（严格要求 JSON 对象；兼容 napi 桥接 >= 2^32 的 JS 安全整数坐标）。
#[derive(Debug)]
pub struct CellDto {
    pub row: usize,
    pub col: usize,
    pub text: String,
}

impl<'de> Deserialize<'de> for CellDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(deserialize_with = "deserialize_usize_compat")]
            row: usize,
            #[serde(deserialize_with = "deserialize_usize_compat")]
            col: usize,
            text: String,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            row: raw.row,
            col: raw.col,
            text: raw.text,
        })
    }
}

/// 视觉重转写回调返回值：`{ cells?: [{ row, col, text }], usage? }`（严格要求 JSON 对象）。
#[derive(Debug, Default)]
pub struct TranscribeDto {
    pub cells: Vec<CellDto>,
    pub usage: Option<UsageDto>,
}

impl<'de> Deserialize<'de> for TranscribeDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            cells: Vec<CellDto>,
            #[serde(default)]
            usage: Option<UsageDto>,
        }
        let raw: Raw = deserialize_object_only(deserializer)?;
        Ok(Self {
            cells: raw.cells,
            usage: raw.usage,
        })
    }
}

impl TranscribeDto {
    pub fn into_transcription(self) -> TableTranscription {
        TableTranscription {
            cells: self
                .cells
                .into_iter()
                .map(|c| TranscribedCell {
                    row: c.row,
                    col: c.col,
                    text: c.text,
                })
                .collect(),
            invalid: 0,
            usage: self.usage.unwrap_or_default().0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_reply_dto_accepts_nested_and_flat_shapes() {
        // 文档所示的嵌套形态（含 camelCase usage / finishReason）
        let nested: ChatReplyDto = serde_json::from_value(json!({
            "message": {
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
                }]
            },
            "finishReason": "tool_calls",
            "usage": { "promptTokens": 120, "completionTokens": 15 }
        }))
        .unwrap();
        let res = nested.into_chat_result().unwrap();
        assert_eq!(res.finish_reason, "tool_calls");
        assert_eq!(res.usage.prompt_tokens, 120);
        assert_eq!(res.usage.completion_tokens, 15);
        assert_eq!(res.message.tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(
            res.message.tool_calls.as_ref().unwrap()[0].function.name,
            "drop"
        );

        // 扁平形态（含 toolCalls 驼峰、双拼写共存且未使用别名带非法类型时仍以规范 snake_case 为准）
        let flat: ChatReplyDto = serde_json::from_value(json!({
            "content": "ok",
            "toolCalls": [{
                "id": "call_2",
                "type": "function",
                "function": { "name": "dismiss", "arguments": "{\"id\":\"it_0001\",\"reason\":\"ok\"}" }
            }],
            "finish_reason": "stop",
            "usage": { "prompt_tokens": 50, "promptTokens": "50", "completion_tokens": 8, "completionTokens": "8" }
        }))
        .unwrap();
        let res = flat.into_chat_result().unwrap();
        assert_eq!(res.message.content.as_deref(), Some("ok"));
        assert_eq!(res.message.tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(res.usage.prompt_tokens, 50);
        assert_eq!(res.usage.completion_tokens, 8);

        // 顶层显式传 `tool_calls: []` 时以顶层为准，不执行附带元数据 `message.tool_calls`
        let explicit_empty: ChatReplyDto = serde_json::from_value(json!({
            "tool_calls": [],
            "message": {
                "tool_calls": [{
                    "id": "raw",
                    "type": "function",
                    "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
                }]
            }
        }))
        .unwrap();
        assert!(
            explicit_empty
                .into_chat_result()
                .unwrap()
                .message
                .tool_calls
                .unwrap()
                .is_empty()
        );

        // 扁平形态同时带字符串 message 元数据或空 tool_calls 的 message 对象：保留顶层 tool_calls
        let with_meta: ChatReplyDto = serde_json::from_value(json!({
            "content": null,
            "tool_calls": [{
                "id": "call_3",
                "type": "function",
                "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
            }],
            "message": "done"
        }))
        .unwrap();
        assert_eq!(
            with_meta
                .into_chat_result()
                .unwrap()
                .message
                .tool_calls
                .unwrap()
                .len(),
            1
        );

        let with_empty_msg: ChatReplyDto = serde_json::from_value(json!({
            "content": null,
            "tool_calls": [{
                "id": "call_4",
                "type": "function",
                "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
            }],
            "message": { "role": "assistant", "content": null, "tool_calls": [] }
        }))
        .unwrap();
        assert_eq!(
            with_empty_msg
                .into_chat_result()
                .unwrap()
                .message
                .tool_calls
                .unwrap()
                .len(),
            1
        );

        // 顶层只给 content（省略 tool_calls）+ 附带诊断 message.tool_calls：按扁平处理，绝不执行嵌套调用
        let flat_content_only: ChatReplyDto = serde_json::from_value(json!({
            "content": "filtered",
            "message": {
                "tool_calls": [{
                    "id": "raw",
                    "type": "function",
                    "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
                }]
            },
            "usage": { "promptTokens": "12" }
        }))
        .unwrap();
        let res = flat_content_only.into_chat_result().unwrap();
        assert_eq!(res.message.content.as_deref(), Some("filtered"));
        assert!(res.message.tool_calls.is_none());
        assert_eq!(res.usage.prompt_tokens, 0);

        // 顶层显式给 `content: null` / `tool_calls: null` + 附带诊断 message：按扁平处理，不执行嵌套调用
        let flat_null: ChatReplyDto = serde_json::from_value(json!({
            "content": null,
            "tool_calls": null,
            "message": {
                "tool_calls": [{
                    "id": "raw",
                    "type": "function",
                    "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
                }]
            }
        }))
        .unwrap();
        let res = flat_null.into_chat_result().unwrap();
        assert!(res.message.content.is_none());
        assert!(res.message.tool_calls.is_none());

        // 纯嵌套形态但字段畸形（无顶层兜底）→ 返回 Err 而非静默变成 llm_no_tool_call
        let bad_nested: ChatReplyDto = serde_json::from_value(json!({
            "message": {
                "tool_calls": [{
                    "id": "call_5",
                    "type": "function",
                    "function": { "name": "drop", "arguments": { "id": "it_0002" } }
                }]
            }
        }))
        .unwrap();
        assert!(bad_nested.into_chat_result().is_err());
    }

    #[test]
    fn verdict_dto_validates_enum() {
        let ok: VerdictDto = serde_json::from_value(json!({
            "verdict": "merge",
            "reason": "同列网格",
            "usage": { "promptTokens": 10 }
        }))
        .unwrap();
        let v = ok.into_verdict().unwrap();
        assert!(v.merge);
        assert_eq!(v.usage.prompt_tokens, 10);

        let bad: VerdictDto = serde_json::from_value(json!({ "verdict": "maybe" })).unwrap();
        assert!(bad.into_verdict().is_err());
    }

    #[test]
    fn ffi_dtos_reject_arrays_and_null_canonical_usage() {
        // 拒绝数组按位置反序列化为结构体
        assert!(serde_json::from_value::<ChatReplyDto>(json!([])).is_err());
        assert!(
            serde_json::from_value::<ChatReplyDto>(json!([{
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": { "name": "drop", "arguments": "{\"id\":\"it_0002\"}" }
                }]
            }]))
            .is_err()
        );
        assert!(serde_json::from_value::<VerdictDto>(json!(["merge"])).is_err());
        assert!(serde_json::from_value::<TranscribeDto>(json!([])).is_err());
        assert!(serde_json::from_value::<UsageDto>(json!([10, 20])).is_err());

        // 规范键显式为 null 时严格拒绝，绝不静默回退到 camelCase
        assert!(
            serde_json::from_value::<UsageDto>(json!({
                "prompt_tokens": null,
                "promptTokens": 5
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<UsageDto>(json!({
                "completion_tokens": null,
                "completionTokens": 3
            }))
            .is_err()
        );
        // 规范键缺失时才用 camelCase；usage 整体为 null 视作默认零统计
        let ok: ChatReplyDto = serde_json::from_value(json!({
            "content": "ok",
            "usage": null
        }))
        .unwrap();
        assert_eq!(ok.into_chat_result().unwrap().usage.prompt_tokens, 0);

        // 嵌套 message 里的位置数组形 tool_calls / function 也必须拒绝
        let arr_tool: ChatReplyDto = serde_json::from_value(json!({
            "message": {
                "tool_calls": [["c1", "function", ["drop", "{\"id\":\"it_0002\"}"]]]
            }
        }))
        .unwrap();
        assert!(arr_tool.into_chat_result().is_err());
        assert!(
            serde_json::from_value::<ChatReplyDto>(json!({
                "tool_calls": [["c1", "function", ["drop", "{\"id\":\"it_0002\"}"]]]
            }))
            .is_err()
        );
        assert!(serde_json::from_value::<CellDto>(json!([0, 0, "x"])).is_err());
        let big_cell_res = serde_json::from_value::<CellDto>(json!({
            "row": 4_294_967_296.0_f64,
            "col": 1,
            "text": "ok"
        }));
        if let Ok(expected) = usize::try_from(4_294_967_296_u64) {
            assert_eq!(big_cell_res.unwrap().row, expected);
        } else {
            assert!(big_cell_res.is_err());
        }
        assert!(
            serde_json::from_value::<CellDto>(json!({ "row": 1.5, "col": 0, "text": "x" }))
                .is_err()
        );

        // napi 桥接 >= 2^32 的 JS 安全整数会以 f64 整数形式传入，UsageDto 应完整保留；小数仍拒绝
        let big_u: UsageDto = serde_json::from_value(json!({
            "promptTokens": 4_294_967_296.0_f64,
            "completion_tokens": 9_007_199_254_740_991.0_f64
        }))
        .unwrap();
        assert_eq!(big_u.0.prompt_tokens, 4_294_967_296);
        assert_eq!(big_u.0.completion_tokens, 9_007_199_254_740_991);
        assert!(serde_json::from_value::<UsageDto>(json!({ "prompt_tokens": 1.5 })).is_err());

        // 无扁平字段时，畸形 message（数组 / null / 标量）必须返回 Err，绝不静默当成空响应
        for bad_msg in [json!([]), json!(null), json!("bad"), json!(123)] {
            let reply: ChatReplyDto =
                serde_json::from_value(json!({ "message": bad_msg })).unwrap();
            assert!(reply.into_chat_result().is_err());
        }

        // 核心公开类型 ToolCall 仍保留默认 Serde 行为（兼容位置编码格式）
        let tc: ToolCall =
            serde_json::from_value(json!(["c1", "function", ["drop", "{}"]])).unwrap();
        assert_eq!(tc.id, "c1");
        assert_eq!(tc.function.name, "drop");
    }

    #[test]
    fn detect_image_mime_handles_common_formats() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00";
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0];
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        let gif87 = b"GIF87a\x01\x00";
        let gif89 = b"GIF89a\x01\x00";
        assert_eq!(detect_image_mime(png), "image/png");
        assert_eq!(detect_image_mime(&jpg), "image/jpeg");
        assert_eq!(detect_image_mime(webp), "image/webp");
        assert_eq!(detect_image_mime(gif87), "image/gif");
        assert_eq!(detect_image_mime(gif89), "image/gif");
        assert_eq!(detect_image_mime(b""), "image/jpeg");
        assert_eq!(detect_image_mime(b"RIFF\x00\x00\x00\x00WAVE"), "image/jpeg");
        assert!(data_url(png).starts_with("data:image/png;base64,"));
        assert!(data_url(webp).starts_with("data:image/webp;base64,"));
    }

    #[test]
    fn http_timeout_retry_after_and_base_url_normalization() {
        assert_eq!(parse_http_timeout_secs(None), DEFAULT_HTTP_TIMEOUT_SECS);
        assert_eq!(
            parse_http_timeout_secs(Some("0")),
            DEFAULT_HTTP_TIMEOUT_SECS
        );
        assert_eq!(
            parse_http_timeout_secs(Some("abc")),
            DEFAULT_HTTP_TIMEOUT_SECS
        );
        assert_eq!(parse_http_timeout_secs(Some("45")), 45);
        assert_eq!(
            parse_http_timeout_secs(Some("99999")),
            MAX_HTTP_TIMEOUT_SECS
        );

        let (u1, c1) = chat_completions_endpoint("https://api.deepseek.com").unwrap();
        assert_eq!(u1.as_str(), "https://api.deepseek.com/chat/completions");
        assert!(!c1);
        let (u2, _) = chat_completions_endpoint("https://api.deepseek.com/").unwrap();
        assert_eq!(u2.as_str(), "https://api.deepseek.com/chat/completions");
        let (u3, _) =
            chat_completions_endpoint("https://dashscope.aliyuncs.com/compatible-mode/v1").unwrap();
        assert_eq!(
            u3.as_str(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );
        let (u4, c4) =
            chat_completions_endpoint(" https://gw.example/v1/?api-version=2024-06-01 ").unwrap();
        assert_eq!(
            u4.as_str(),
            "https://gw.example/v1/chat/completions?api-version=2024-06-01"
        );
        assert!(c4);
        assert!(chat_completions_endpoint("ftp://example.com/v1").is_err());
        assert!(chat_completions_endpoint("not-a-url").is_err());

        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after(&h), None);
        h.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(5)));
        h.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(
            parse_retry_after(&h),
            Some(Duration::from_secs(MAX_RETRY_AFTER_SECS))
        );
        h.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&h), None);
    }

    #[tokio::test]
    async fn image_dir_loader_blocks_traversal_and_symlink_escape() {
        struct TempCleanup(PathBuf);
        impl Drop for TempCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "mineru_refine_img_loader_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(unique);
        let _cleanup = TempCleanup(root.clone());
        let base = root.join("doc");
        let images = base.join("images");
        std::fs::create_dir_all(&images).unwrap();
        std::fs::write(images.join("ok.jpg"), b"ok-bytes").unwrap();
        std::fs::write(root.join("secret.txt"), b"outside").unwrap();

        let loader = ImageDirLoader::new(&base);
        assert_eq!(
            loader.load("images/ok.jpg").await.as_deref(),
            Some(b"ok-bytes".as_slice())
        );
        assert_eq!(
            loader.load("./images/ok.jpg").await.as_deref(),
            Some(b"ok-bytes".as_slice())
        );

        // 空路径 / 目录 / 绝对路径 / 父目录穿越全拒绝
        assert!(loader.load("").await.is_none());
        assert!(loader.load(".").await.is_none());
        assert!(loader.load("images").await.is_none());
        assert!(loader.load("images/ok.jpg\0").await.is_none());
        assert!(
            loader
                .load(root.join("secret.txt").to_str().unwrap())
                .await
                .is_none()
        );
        assert!(loader.load("../secret.txt").await.is_none());
        assert!(loader.load("images/../../secret.txt").await.is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("secret.txt"), images.join("escape.jpg")).unwrap();
            std::os::unix::fs::symlink(images.join("ok.jpg"), images.join("inner_link.jpg"))
                .unwrap();
            assert!(loader.load("images/escape.jpg").await.is_none());
            assert_eq!(
                loader.load("images/inner_link.jpg").await.as_deref(),
                Some(b"ok-bytes".as_slice())
            );
        }
    }
}
