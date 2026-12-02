// napi-rs 绑定：Bun/Node 直接 import 原生插件。
// items 收/发普通 JS 对象（serde-json 桥接），refine 是真 async（napi tokio runtime）。

use mineru_refine_core::llm::{ChatReplyDto, TranscribeDto, VerdictDto};
use mineru_refine_core::refine::build_default_vision;
use mineru_refine_core::types::MineruItem;
use mineru_refine_core::{
    ChatClient, ChatResult, LlmError, Message, ModelConfig, Progress, RefineOptions,
    SplitTableVerdict, TableTranscription, VisionClient,
};
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use std::sync::{Arc, OnceLock};

// ── T2 逃生口：用户在 JS 里实现接口（非 OpenAI 兼容后端）──
// 回调经 ThreadsafeFunction 在原生线程投递、返回 Promise（tokio 桥接 await）。
// chat 收 (messages, tools)（JSON 原生形状）；视觉收 (Buffer, ...)；均返回 dict。

// 仅用于内部 struct 字段（避免 clippy::type_complexity）。
type ChatTsfn = ThreadsafeFunction<
    FnArgs<(Value, Value)>,
    Promise<Value>,
    FnArgs<(Value, Value)>,
    Status,
    false,
>;
type VisionJudgeTsfn = ThreadsafeFunction<
    FnArgs<(Buffer, Buffer)>,
    Promise<Value>,
    FnArgs<(Buffer, Buffer)>,
    Status,
    false,
>;
type VisionTranscribeTsfn = ThreadsafeFunction<
    FnArgs<(Buffer, String)>,
    Promise<Value>,
    FnArgs<(Buffer, String)>,
    Status,
    false,
>;

/// JS 回调包装器工厂（在 JS 线程执行，按回调类型传入 `kind`: "chat" | "judge" | "transcribe"）：
/// - 捕获所有同步抛错（含 `throw "boom"` 等非 Error 原始值）与异步拒绝，归一化为 rejected `Error` Promise；
/// - 通过 `in` 读取已知字段（兼容普通对象、原型链继承字段与 ES class getter），仅提取必要字段，
///   丢弃不可转 JSON 的无关诊断字段（如 `NaN` / `BigInt` / 函数 / 循环引用）；
/// - `usage` 的规范 snake_case 透传给 Rust 严格校验，camelCase 别名仅在非负安全整数时保留（`NaN` 等忽略）；
/// - `chat` 若顶层存在任意扁平字段（含 `undefined` 或 class getter `get toolCalls()`），绝不读取 `message`。
const CALLBACK_WRAPPER_FACTORY: &str = r#"(kind) => (fn) => {
  if (typeof fn !== "function") {
    throw new TypeError("Callback must be a function");
  }
  const abByteLen = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, "byteLength")?.get;
  const sabByteLen =
    typeof SharedArrayBuffer === "function"
      ? Object.getOwnPropertyDescriptor(SharedArrayBuffer.prototype, "byteLength")?.get
      : undefined;
  const isAnyArrayBuffer = (v) => {
    if (abByteLen) {
      try { abByteLen.call(v); return true; } catch (_) {}
    }
    if (sabByteLen) {
      try { sabByteLen.call(v); return true; } catch (_) {}
    }
    return false;
  };
  const isObj = (v) =>
    v !== null &&
    typeof v === "object" &&
    !Array.isArray(v) &&
    !ArrayBuffer.isView(v) &&
    !isAnyArrayBuffer(v);
  const MAX_U64 = 18446744073709551615n;
  const isNonNegU64 = (v) =>
    (typeof v === "number" && Number.isInteger(v) && v >= 0 && Number.isSafeInteger(v)) ||
    (typeof v === "bigint" && v >= 0n && v <= MAX_U64);
  const requireStr = (v, name) => {
    if (typeof v !== "string") {
      throw new TypeError(name + " must be a string");
    }
    return v;
  };
  const requireStrOrNull = (v, name) => {
    if (v !== null && typeof v !== "string") {
      throw new TypeError(name + " must be a string or null");
    }
    return v;
  };
  const requireNonNegInt = (v, name) => {
    if (!isNonNegU64(v)) {
      throw new TypeError(name + " must be a non-negative integer");
    }
    return v;
  };
  const hasProp = (obj, k) => {
    let cur = obj;
    let own = true;
    while (cur !== null && cur !== Object.prototype) {
      const desc = Object.getOwnPropertyDescriptor(cur, k);
      if (desc) {
        return (
          own ||
          desc.enumerable ||
          typeof desc.get === "function" ||
          typeof desc.value !== "function"
        );
      }
      cur = Object.getPrototypeOf(cur);
      own = false;
    }
    return false;
  };
  const copyStrIfDef = (src, dst, k, name) => {
    if (hasProp(src, k)) {
      const v = src[k];
      if (v !== undefined) dst[k] = requireStr(v, name || k);
    }
  };
  const copyStrOrNullIfDef = (src, dst, k, name) => {
    if (hasProp(src, k)) {
      const v = src[k];
      if (v !== undefined) dst[k] = requireStrOrNull(v, name || k);
    }
  };
  const copyStrCanonOrCamel = (src, dst, canon, camel) => {
    if (hasProp(src, canon)) {
      const v = src[canon];
      if (v !== undefined) {
        dst[canon] = requireStr(v, canon);
        return;
      }
    }
    if (hasProp(src, camel)) {
      const v = src[camel];
      if (v !== undefined) dst[camel] = requireStr(v, camel);
    }
  };
  const normUsage = (u) => {
    if (u === null) return null;
    if (!isObj(u)) {
      throw new TypeError("usage must be an object or null");
    }
    const out = Object.create(null);
    if (hasProp(u, "prompt_tokens")) {
      const v = u.prompt_tokens;
      if (v !== undefined) out.prompt_tokens = requireNonNegInt(v, "usage.prompt_tokens");
    }
    if (out.prompt_tokens === undefined && hasProp(u, "promptTokens")) {
      const v = u.promptTokens;
      if (isNonNegU64(v)) out.promptTokens = v;
    }
    if (hasProp(u, "completion_tokens")) {
      const v = u.completion_tokens;
      if (v !== undefined) out.completion_tokens = requireNonNegInt(v, "usage.completion_tokens");
    }
    if (out.completion_tokens === undefined && hasProp(u, "completionTokens")) {
      const v = u.completionTokens;
      if (isNonNegU64(v)) out.completionTokens = v;
    }
    return out;
  };
  const normToolCalls = (tc) => {
    if (tc === null) return null;
    if (!Array.isArray(tc)) {
      throw new TypeError("tool_calls must be an array or null");
    }
    const len = tc.length;
    const arr = [];
    for (let i = 0; i < len; i++) {
      const item = tc[i];
      if (!isObj(item)) {
        throw new TypeError("tool_calls[" + i + "] must be an object");
      }
      const o = Object.create(null);
      copyStrIfDef(item, o, "id", "tool_call.id");
      copyStrIfDef(item, o, "type", "tool_call.type");
      if (hasProp(item, "function")) {
        const fnObj = item.function;
        if (fnObj !== undefined) {
          if (!isObj(fnObj)) {
            throw new TypeError("tool_call.function must be an object");
          }
          const f = Object.create(null);
          copyStrIfDef(fnObj, f, "name", "tool_call.function.name");
          copyStrIfDef(fnObj, f, "arguments", "tool_call.function.arguments");
          o.function = f;
        }
      }
      arr.push(o);
    }
    return arr;
  };
  const copyToolCalls = (src, dst) => {
    if (hasProp(src, "tool_calls")) {
      const v = src.tool_calls;
      if (v !== undefined) {
        dst.tool_calls = normToolCalls(v);
        return;
      }
    }
    if (hasProp(src, "toolCalls")) {
      const v = src.toolCalls;
      if (v !== undefined) dst.toolCalls = normToolCalls(v);
    }
  };
  const normalize = (res) => {
    if (!isObj(res)) {
      throw new TypeError("Callback result must be an object");
    }
    const out = Object.create(null);
    if (hasProp(res, "usage")) {
      const u = res.usage;
      if (u !== undefined) out.usage = normUsage(u);
    }
    if (kind === "chat") {
      copyStrCanonOrCamel(res, out, "finish_reason", "finishReason");
      if (hasProp(res, "content") || hasProp(res, "tool_calls") || hasProp(res, "toolCalls")) {
        copyStrOrNullIfDef(res, out, "content", "content");
        copyToolCalls(res, out);
      } else if (hasProp(res, "message")) {
        const m = res.message;
        if (m !== undefined) {
          if (!isObj(m)) {
            throw new TypeError("message must be an object");
          }
          const msg = Object.create(null);
          copyStrOrNullIfDef(m, msg, "content", "message.content");
          copyToolCalls(m, msg);
          out.message = msg;
        }
      }
    } else if (kind === "judge") {
      copyStrIfDef(res, out, "verdict", "verdict");
      copyStrIfDef(res, out, "reason", "reason");
    } else if (kind === "transcribe") {
      if (hasProp(res, "cells")) {
        const cells = res.cells;
        if (cells !== undefined) {
          if (!Array.isArray(cells)) {
            throw new TypeError("cells must be an array");
          }
          const len = cells.length;
          const arr = [];
          for (let i = 0; i < len; i++) {
            const c = cells[i];
            if (!isObj(c)) {
              throw new TypeError("cells[" + i + "] must be an object");
            }
            const o = Object.create(null);
            if (hasProp(c, "row")) {
              const r = c.row;
              if (r !== undefined) o.row = requireNonNegInt(r, "cell.row");
            }
            if (hasProp(c, "col")) {
              const col = c.col;
              if (col !== undefined) o.col = requireNonNegInt(col, "cell.col");
            }
            copyStrIfDef(c, o, "text", "cell.text");
            arr.push(o);
          }
          out.cells = arr;
        }
      }
    }
    return out;
  };
  return (...args) => {
    try {
      return Promise.resolve(fn(...args))
        .then(normalize)
        .catch((e) => {
          throw e instanceof Error ? e : new Error(String(e));
        });
    } catch (e) {
      return Promise.reject(e instanceof Error ? e : new Error(String(e)));
    }
  };
}"#;

/// onProgress 包装器：校验可调用并吞掉回调同步抛错（不打断清洗，也不触发 N-API 未捕获异常）。
const PROGRESS_CALLBACK_WRAPPER: &str = r#"(fn) => {
  if (typeof fn !== "function") {
    throw new TypeError("Callback must be a function");
  }
  return (p) => {
    try { fn(p); } catch (_) {}
  };
}"#;

type JsAnyFn<'a> = Function<'a, Unknown<'a>, Unknown<'a>>;
type JsWrapperFn<'a, Args> = Function<'a, JsAnyFn<'a>, Function<'a, Args, Promise<Value>>>;

fn wrap_callback_tsfn<Args>(
    env: &Env,
    kind: &str,
    func: JsAnyFn<'_>,
) -> Result<ThreadsafeFunction<Args, Promise<Value>, Args, Status, false>>
where
    Args: 'static + JsValuesTupleIntoVec,
{
    let factory: Function<'_, String, JsWrapperFn<'_, Args>> =
        env.run_script(CALLBACK_WRAPPER_FACTORY)?;
    let wrapper = factory.call(kind.to_string())?;
    let wrapped = wrapper.call(func)?;
    wrapped
        .build_threadsafe_function::<Args>()
        .callee_handled::<false>()
        .build()
}

fn wrap_progress_tsfn(
    env: &Env,
    func: Function<'_, Unknown<'_>, Unknown<'_>>,
) -> Result<ThreadsafeFunction<Value, (), Value, Status, false>> {
    let wrapper: Function<'_, Function<'_, Unknown<'_>, Unknown<'_>>, Function<'_, Value, ()>> =
        env.run_script(PROGRESS_CALLBACK_WRAPPER)?;
    let wrapped = wrapper.call(func)?;
    wrapped
        .build_threadsafe_function::<Value>()
        .callee_handled::<false>()
        .build()
}

struct JsChatClient {
    tsfn: ChatTsfn,
}

#[async_trait::async_trait]
impl ChatClient for JsChatClient {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &Value,
    ) -> std::result::Result<ChatResult, LlmError> {
        let msgs = serde_json::to_value(messages)
            .map_err(|e| LlmError(format!("messages 序列化失败: {e}")))?;
        let promise = self
            .tsfn
            .call_async_catch(FnArgs::from((msgs, tools.clone())))
            .await
            .map_err(|e| LlmError(format!("JS chat 回调投递/同步抛错: {e}")))?;
        let ret = promise
            .await
            .map_err(|e| LlmError(format!("JS chat 回调抛错: {e}")))?;
        let reply: ChatReplyDto =
            serde_json::from_value(ret).map_err(|e| LlmError(format!("JS chat 返回非法: {e}")))?;
        reply.into_chat_result()
    }
}

struct JsVisionClient {
    judge: Option<VisionJudgeTsfn>,
    /// 仅覆盖 visionTranscribe 时，延迟到实际触发 split_table 裁决（核心 fail-open 保护内）
    /// 再按 modelConfig / env 构造默认视觉客户端，避免无拆表或 TLS 异常时绕过 fail-open。
    fallback_model_config: Option<ModelConfig>,
    fallback_judge: OnceLock<std::result::Result<Arc<dyn VisionClient>, String>>,
    transcribe: Option<VisionTranscribeTsfn>,
}

#[async_trait::async_trait]
impl VisionClient for JsVisionClient {
    async fn judge_split_table(
        &self,
        img_a: &[u8],
        img_b: &[u8],
    ) -> std::result::Result<SplitTableVerdict, LlmError> {
        if let Some(tsfn) = &self.judge {
            let promise = tsfn
                .call_async_catch(FnArgs::from((
                    Buffer::from(img_a.to_vec()),
                    Buffer::from(img_b.to_vec()),
                )))
                .await
                .map_err(|e| LlmError(format!("JS judge 回调投递/同步抛错: {e}")))?;
            let ret = promise
                .await
                .map_err(|e| LlmError(format!("JS judge 回调抛错: {e}")))?;
            let dto: VerdictDto = serde_json::from_value(ret)
                .map_err(|e| LlmError(format!("judge 返回非法: {e}")))?;
            return dto.into_verdict();
        }
        let fallback = self.fallback_judge.get_or_init(|| {
            build_default_vision(self.fallback_model_config.as_ref()).map_err(|e| e.to_string())
        });
        match fallback {
            Ok(v) => v.judge_split_table(img_a, img_b).await,
            Err(e) => Err(LlmError(e.clone())),
        }
    }

    async fn transcribe_table(
        &self,
        img: &[u8],
        cells_render: &str,
    ) -> std::result::Result<TableTranscription, LlmError> {
        let Some(tsfn) = &self.transcribe else {
            return Err(LlmError("未提供 visionTranscribe 回调".into()));
        };
        let promise = tsfn
            .call_async_catch(FnArgs::from((
                Buffer::from(img.to_vec()),
                cells_render.to_string(),
            )))
            .await
            .map_err(|e| LlmError(format!("JS transcribe 回调投递/同步抛错: {e}")))?;
        let ret = promise
            .await
            .map_err(|e| LlmError(format!("JS transcribe 回调抛错: {e}")))?;
        let dto: TranscribeDto = serde_json::from_value(ret)
            .map_err(|e| LlmError(format!("transcribe 返回非法: {e}")))?;
        Ok(dto.into_transcription())
    }
}

fn parse_items(items: Value) -> Result<Vec<MineruItem>> {
    serde_json::from_value(items)
        .map_err(|e| Error::from_reason(format!("items 必须是 content_list（对象数组）: {e}")))
}

#[napi(object)]
#[derive(Default)]
pub struct RefineOpts {
    /// 源文件 SHA256；提供时启用进程内缓存
    pub sha256: Option<String>,
    /// 外层循环硬上限；不传则自适应（随疑点数 48~512）
    pub max_iterations: Option<u32>,
    /// 疑点并行裁决数，默认 8；1 = 严格串行
    pub concurrency: Option<u32>,
    /// MinerU 产物目录绝对路径；提供则 split_table 启用 Qwen-VL 视觉裁决
    pub image_dir: Option<String>,
    /// OCR 字符混淆修正层（opt-in，默认关）。开启后输出契约变为：
    /// 核心层只删不增 + 混淆层在准入名单内做稀疏一换一替换（全量进 report.confusionFixes）
    pub fix_ocr_confusion: Option<bool>,
    /// 混淆准入名单补充对：每项恰好 2 个不同字符（如 "0D" 表示 0↔D 互换可直接落地）
    pub extra_confusion_pairs: Option<Vec<String>>,
    /// 重度乱码表的视觉重转写层（opt-in，默认关）。机械检测（词典覆盖率塌方）选定目标，
    /// Qwen-VL 对照 img_path 截图逐单元格重转写（全量进 report.tableRewrites，可程序化撤销）。
    /// 开启时必须提供 imageDir。
    pub rewrite_garbled_tables: Option<bool>,
    /// 乱码表降级兜底（opt-in，默认关；纯机械，不依赖 LLM/VL）。跑在重转写层之后：
    /// 仍判废且有 img_path 的表整项降级为 image（table_body 删除并进 removedSpans，
    /// report.tableDegraded 计数）。两层都开 = 先救、救不回再降。
    pub degrade_garbled_tables: Option<bool>,
    /// T1 配置驱动换模型（见 docs/model-abstraction.md）。JSON 原生形状：
    /// `{ reasoning?: { provider?, model, key?, baseUrl? }, vision?: {...} }`。
    /// 不传 chat/vision 回调时生效：有对应角色 → 走 genai 多厂商适配器，否则回落 env 默认。
    pub model_config: Option<Value>,
}

/// MinerU content_list 清洗。fail-open：任何异常原样返回输入（report.failOpen=true）。
/// 返回 { items, provenance, report }，schema 与 TS/HTTP 版完全一致。
///
/// onProgress 可选：清洗阶段每轮迭代回调一次，参数 { iterations, maxIterations,
/// worklistRemaining, inputSuspects }。回调在原生线程上以 NonBlocking 模式投递，
/// 不阻塞清洗；不传则零开销、行为与原先一致。
#[napi]
#[allow(clippy::too_many_arguments)]
pub fn refine<'env>(
    env: &'env Env,
    items: Value,
    opts: Option<RefineOpts>,
    #[napi(ts_arg_type = "((progress: any) => void) | undefined | null")] on_progress: Option<
        Function<'env, Unknown<'env>, Unknown<'env>>,
    >,
    #[napi(ts_arg_type = "((messages: any, tools: any) => Promise<any> | any) | undefined | null")]
    chat: Option<Function<'env, Unknown<'env>, Unknown<'env>>>,
    #[napi(
        ts_arg_type = "((imgA: ImageBuffer, imgB: ImageBuffer) => Promise<any> | any) | undefined | null"
    )]
    vision_judge: Option<Function<'env, Unknown<'env>, Unknown<'env>>>,
    #[napi(
        ts_arg_type = "((img: ImageBuffer, cellsRender: string) => Promise<any> | any) | undefined | null"
    )]
    vision_transcribe: Option<Function<'env, Unknown<'env>, Unknown<'env>>>,
) -> Result<PromiseRaw<'env, Value>> {
    let opts = opts.unwrap_or_default();
    let rewrite_garbled_tables = opts.rewrite_garbled_tables.unwrap_or(false);
    // 在 JS 线程把回调包装为归一化 ThreadsafeFunction（其余输入校验放进 spawn_future，
    // 保证非法 items / modelConfig 像 async fn 一样返回 rejected Promise 而非同步抛错）。
    let chat_tsfn = match chat {
        Some(f) => Some(wrap_callback_tsfn(env, "chat", f)?),
        None => None,
    };
    let judge_tsfn = match vision_judge {
        Some(f) => Some(wrap_callback_tsfn(env, "judge", f)?),
        None => None,
    };
    let transcribe_tsfn = match vision_transcribe {
        Some(f) => {
            // 先校验回调可调用；未开启 rewriteGarbledTables 时不装配，避免闲置回调禁用 sha256 缓存。
            let tsfn = wrap_callback_tsfn(env, "transcribe", f)?;
            rewrite_garbled_tables.then_some(tsfn)
        }
        None => None,
    };
    let progress_tsfn = match on_progress {
        Some(f) => Some(wrap_progress_tsfn(env, f)?),
        None => None,
    };
    env.spawn_future(async move {
        let items = parse_items(items)?;
        // T1：配置驱动换模型（modelConfig JSON → ModelConfig）
        let model_config: Option<ModelConfig> = match opts.model_config {
            Some(v) => Some(
                serde_json::from_value(v)
                    .map_err(|e| Error::from_reason(format!("modelConfig 配置非法: {e}")))?,
            ),
            None => None,
        };
        // T2：用户实现接口逃生口（比 modelConfig 优先级更高）
        let chat_client =
            chat_tsfn.map(|tsfn| Arc::new(JsChatClient { tsfn }) as Arc<dyn ChatClient>);
        // 仅当 visionJudge 存在，或 rewriteGarbledTables 开启且传了 visionTranscribe 时才装配
        // 自定义视觉客户端——避免闲置的 visionTranscribe 无端禁用 sha256 缓存。
        let vision_client = if judge_tsfn.is_some() || transcribe_tsfn.is_some() {
            let fallback_model_config = if judge_tsfn.is_none() {
                model_config.clone()
            } else {
                None
            };
            Some(Arc::new(JsVisionClient {
                judge: judge_tsfn,
                fallback_model_config,
                fallback_judge: OnceLock::new(),
                transcribe: transcribe_tsfn,
            }) as Arc<dyn VisionClient>)
        } else {
            None
        };
        let progress = progress_tsfn.map(|cb| {
            Arc::new(move |p: Progress| {
                if let Ok(v) = serde_json::to_value(&p) {
                    cb.call(v, ThreadsafeFunctionCallMode::NonBlocking);
                }
            }) as mineru_refine_core::ProgressSink
        });
        let refine_opts = RefineOptions {
            sha256: opts.sha256,
            max_iterations: opts.max_iterations.map(u64::from),
            concurrency: opts.concurrency.map(|c| c as usize),
            image_dir: opts.image_dir.map(Into::into),
            fix_ocr_confusion: opts.fix_ocr_confusion.unwrap_or(false),
            extra_confusion_pairs: opts.extra_confusion_pairs.unwrap_or_default(),
            rewrite_garbled_tables,
            degrade_garbled_tables: opts.degrade_garbled_tables.unwrap_or(false),
            model_config,
            chat: chat_client,
            vision: vision_client,
            progress,
            ..RefineOptions::default()
        };
        let result = mineru_refine_core::refine(items, refine_opts).await;
        serde_json::to_value(result).map_err(|e| Error::from_reason(e.to_string()))
    })
}

/// items → full.md 文本（确定性重渲染，与 MinerU pipeline 拼接规则对齐）。
#[napi]
pub fn render_markdown(items: Value) -> Result<String> {
    Ok(mineru_refine_core::render_markdown(&parse_items(items)?))
}

/// 探测器独立调用：返回疑点列表（kind/itemId/evidence/hasOp），不打 LLM。
#[napi]
pub fn detect_suspects(items: Value) -> Result<Value> {
    let suspects = mineru_refine_core::detect_items(&parse_items(items)?);
    serde_json::to_value(suspects).map_err(|e| Error::from_reason(e.to_string()))
}

/// 测试/运维用：清空进程内缓存。
#[napi]
pub fn clear_refine_cache() {
    mineru_refine_core::clear_refine_cache();
}

#[napi]
pub const REFINE_LOGIC_VERSION: &str = mineru_refine_core::REFINE_LOGIC_VERSION;

#[napi]
pub const MODEL_ID: &str = mineru_refine_core::MODEL_ID;

#[napi]
pub const PROMPT_VERSION: &str = mineru_refine_core::PROMPT_VERSION;

#[napi]
pub const CONFUSION_PROMPT_VERSION: &str = mineru_refine_core::CONFUSION_PROMPT_VERSION;

#[napi]
pub const GARBLED_PROMPT_VERSION: &str = mineru_refine_core::GARBLED_PROMPT_VERSION;

#[napi]
pub const DEGRADE_VERSION: &str = mineru_refine_core::DEGRADE_VERSION;
