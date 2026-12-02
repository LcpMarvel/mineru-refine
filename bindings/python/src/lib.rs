// PyO3 绑定：mineru_refine.refine(items, ...) -> dict。
// items 收/发普通 Python 对象（list[dict]），经 pythonize 与 Rust 核心互转。
// LLM 调用在独立 tokio runtime 上跑，期间释放 GIL（不卡住调用方解释器）。

use mineru_refine_core::llm::{
    AssistantMessage, CellDto, ToolCall, ToolCallFunction, TranscribeDto, UsageDto, VerdictDto,
};
use mineru_refine_core::types::MineruItem;
use mineru_refine_core::{
    ChatClient, ChatResult, LlmError, Message, ModelConfig, Progress, RefineOptions,
    SplitTableVerdict, TableTranscription, Usage, VisionClient,
    render_markdown as core_render_markdown,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyFrozenSet, PyMapping, PySequence, PySet, PyString, PyType,
};
use pythonize::{depythonize, pythonize};
use serde_json::Value;
use std::sync::{Arc, LazyLock};

/// 只读查找 Mapping 中与指定字符串键匹配的原键对象：
/// 不调用 `Mapping.__contains__`（或 `KeysView.__contains__`），因为二者默认回退到 `__getitem__`，
/// 在包装了 `defaultdict` 的自定义 Mapping 上会触发 `__missing__` 注入默认键；
/// 返回原键对象以兼容依赖键身份（如 `str, Enum`）的自定义 Mapping；若 `keys()` 抛错则向上透传。
fn py_mapping_find_key<'py>(
    mapping: &Bound<'py, PyMapping>,
    key: &str,
) -> Result<Option<Bound<'py, PyAny>>, LlmError> {
    let keys = mapping
        .keys()
        .map_err(|e| LlmError(format!("枚举 mapping 键失败: {e}")))?;
    for k in keys.iter() {
        if k.is_instance_of::<PyString>()
            && let Ok(s) = k.extract::<String>()
            && s == key
        {
            return Ok(Some(k));
        }
    }
    Ok(None)
}

/// 判断对象是否是 dataclass 实例（排除 dataclass 类对象本身）。
fn py_is_dataclass_instance(py: Python<'_>, obj: &Bound<'_, PyAny>) -> bool {
    if obj.is_instance_of::<PyType>() {
        return false;
    }
    py.import("dataclasses")
        .and_then(|m| m.call_method1("is_dataclass", (obj,)))
        .and_then(|v| v.extract::<bool>())
        .unwrap_or(false)
}

/// 判断 dataclass 实例是否声明了指定字段（仅匹配 `dataclasses.fields(obj)` 声明字段，
/// 与声明结构保持一致，不把 `@property` 便捷属性误判为扁平响应字段）。
fn py_dataclass_has_field(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    key: &str,
) -> Result<bool, LlmError> {
    let dc = py
        .import("dataclasses")
        .map_err(|e| LlmError(format!("导入 dataclasses 失败: {e}")))?;
    let fields = dc
        .call_method1("fields", (obj,))
        .map_err(|e| LlmError(format!("枚举 dataclass 字段失败: {e}")))?;
    let iter = fields
        .try_iter()
        .map_err(|e| LlmError(format!("遍历 dataclass 字段失败: {e}")))?;
    for field in iter {
        let field = field.map_err(|e| LlmError(format!("遍历 dataclass 字段失败: {e}")))?;
        let name: String = field
            .getattr("name")
            .and_then(|n| n.extract::<String>())
            .map_err(|e| LlmError(format!("读取 dataclass 字段名失败: {e}")))?;
        if name == key {
            return Ok(true);
        }
    }
    Ok(false)
}

fn py_is_obj(py: Python<'_>, obj: &Bound<'_, PyAny>) -> bool {
    py_is_dataclass_instance(py, obj) || obj.cast::<PyMapping>().is_ok()
}

/// dataclass 优先于 Mapping：若对象同时是 dataclass 与 Mapping（如映射视图省略了 `None` 字段），
/// 显式声明的 dataclass 字段（含 `content=None`）优先命中，避免误落回嵌套 `message.tool_calls`。
fn py_has_key(py: Python<'_>, obj: &Bound<'_, PyAny>, key: &str) -> Result<bool, LlmError> {
    if py_is_dataclass_instance(py, obj) && py_dataclass_has_field(py, obj, key)? {
        return Ok(true);
    }
    if let Ok(mapping) = obj.cast::<PyMapping>() {
        return Ok(py_mapping_find_key(mapping, key)?.is_some());
    }
    Ok(false)
}

/// 无副作用只读取值：dataclass 优先（查 `dataclasses.fields(obj)` 声明字段再 `getattr`，
/// 兼容 `@dataclass(slots=True)` 与 `ClassVar`），否则对 Mapping 核对实际枚举的 `keys()` 并用原键对象 `get_item`。
fn py_get_present<'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
    key: &str,
) -> Result<Option<Bound<'py, PyAny>>, LlmError> {
    if py_is_dataclass_instance(py, obj) && py_dataclass_has_field(py, obj, key)? {
        return obj
            .getattr(key)
            .map(Some)
            .map_err(|e| LlmError(format!("读取字段 {key} 失败: {e}")));
    }
    if let Ok(mapping) = obj.cast::<PyMapping>() {
        if let Some(orig_key) = py_mapping_find_key(mapping, key)? {
            return mapping
                .get_item(orig_key)
                .map(Some)
                .map_err(|e| LlmError(format!("读取字段 {key} 失败: {e}")));
        }
        return Ok(None);
    }
    Ok(None)
}

fn py_as_plain_u64(v: &Bound<'_, PyAny>) -> Option<u64> {
    if v.is_instance_of::<PyBool>() {
        return None;
    }
    // extract::<u64>() 遵循 Python __index__ 协议：兼容 int / numpy.int64 / 自定义整数类，
    // 同时拒绝 float / Decimal / str / None / 负数 / 溢出。
    v.extract::<u64>().ok()
}

fn py_as_plain_usize(v: &Bound<'_, PyAny>) -> Option<usize> {
    if v.is_instance_of::<PyBool>() {
        return None;
    }
    v.extract::<usize>().ok()
}

/// 仅接受有限序列（list / tuple / Sequence，拒绝 str / bytes / bytearray / memoryview / Mapping / 无限迭代器）。
fn py_is_finite_sequence(v: &Bound<'_, PyAny>) -> bool {
    !v.is_instance_of::<PyString>()
        && !v.is_instance_of::<PyBytes>()
        && !v.is_instance_of::<PyByteArray>()
        && !v.is_instance_of::<pyo3::types::PyMemoryView>()
        && v.cast::<PyMapping>().is_err()
        && v.cast::<PySequence>().is_ok()
}

/// 从 Python 回调返回值（dict / defaultdict / Mapping / dataclass / slotted dataclass）无副作用提取 `Usage`：
/// - 规范 `prompt_tokens` / `completion_tokens` 严格校验为非负整数；
/// - `promptTokens` / `completionTokens` 别名仅作尽力兜底（非 int/Decimal 等忽略不报错）；
/// - 绝不通过 `get_item`/`__contains__` 触发 `defaultdict.__missing__` 污染原对象。
fn extract_py_usage(py: Python<'_>, ret: &Bound<'_, PyAny>) -> Result<Usage, LlmError> {
    let Some(usage_obj) = py_get_present(py, ret, "usage")? else {
        return Ok(Usage::default());
    };
    if usage_obj.is_none() {
        return Ok(Usage::default());
    }
    if !py_is_obj(py, &usage_obj) {
        return Err(LlmError("usage 必须是 mapping 或 dataclass".into()));
    }
    let read_pair = |canonical: &str, camel: &str| -> Result<u64, LlmError> {
        if let Some(v) = py_get_present(py, &usage_obj, canonical)? {
            return py_as_plain_u64(&v)
                .ok_or_else(|| LlmError(format!("usage.{canonical} 必须是非负整数")));
        }
        Ok(py_get_present(py, &usage_obj, camel)?
            .and_then(|v| py_as_plain_u64(&v))
            .unwrap_or(0))
    };
    Ok(Usage {
        prompt_tokens: read_pair("prompt_tokens", "promptTokens")?,
        completion_tokens: read_pair("completion_tokens", "completionTokens")?,
    })
}

fn py_get_required_str(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    key: &str,
    ctx: &str,
) -> Result<String, LlmError> {
    let Some(v) = py_get_present(py, obj, key)? else {
        return Err(LlmError(format!("{ctx} 缺少必填字段 {key}")));
    };
    v.extract::<String>()
        .map_err(|_| LlmError(format!("{ctx}.{key} 必须是字符串")))
}

fn extract_py_tool_call(py: Python<'_>, item: &Bound<'_, PyAny>) -> Result<ToolCall, LlmError> {
    if !py_is_obj(py, item) {
        return Err(LlmError(
            "tool_calls 元素必须是 mapping 或 dataclass".into(),
        ));
    }
    let id = py_get_required_str(py, item, "id", "tool_call")?;
    let call_type = py_get_required_str(py, item, "type", "tool_call")?;
    let Some(func_obj) = py_get_present(py, item, "function")? else {
        return Err(LlmError("tool_call 缺少必填字段 function".into()));
    };
    if !py_is_obj(py, &func_obj) {
        return Err(LlmError(
            "tool_call.function 必须是 mapping 或 dataclass".into(),
        ));
    }
    let name = py_get_required_str(py, &func_obj, "name", "tool_call.function")?;
    let arguments = py_get_required_str(py, &func_obj, "arguments", "tool_call.function")?;
    Ok(ToolCall {
        id,
        call_type,
        function: ToolCallFunction { name, arguments },
    })
}

/// 遍历有限集合容器：支持 `set` / `frozenset` 以及有限 `Sequence`（按 `0..len` 索引读取，
/// 拒绝 str / bytes / bytearray / memoryview / Mapping / 无限迭代器，且不按上报长度预分配内存）。
fn py_for_each_finite<'py, F>(val: &Bound<'py, PyAny>, ctx: &str, mut f: F) -> Result<(), LlmError>
where
    F: FnMut(Bound<'py, PyAny>) -> Result<(), LlmError>,
{
    if val.cast::<PySet>().is_ok() || val.cast::<PyFrozenSet>().is_ok() {
        // 使用可失败迭代 try_iter() 而非 PySet::iter()：后者在 set 子类 __iter__ 抛错时会直接 panic。
        let iter = val
            .try_iter()
            .map_err(|e| LlmError(format!("迭代 {ctx} 失败: {e}")))?;
        for entry in iter {
            let entry = entry.map_err(|e| LlmError(format!("迭代 {ctx} 失败: {e}")))?;
            f(entry)?;
        }
        return Ok(());
    }
    if !py_is_finite_sequence(val) {
        return Err(LlmError(format!("{ctx} 必须是有限序列或集合")));
    }
    let seq = val
        .cast::<PySequence>()
        .map_err(|_| LlmError(format!("{ctx} 必须是有限序列或集合")))?;
    let len = seq
        .len()
        .map_err(|e| LlmError(format!("读取 {ctx} 长度失败: {e}")))?;
    for i in 0..len {
        let entry = seq
            .get_item(i)
            .map_err(|e| LlmError(format!("读取 {ctx}[{i}] 失败: {e}")))?;
        f(entry)?;
    }
    Ok(())
}

fn extract_py_tool_calls(
    py: Python<'_>,
    val: &Bound<'_, PyAny>,
) -> Result<Option<Vec<ToolCall>>, LlmError> {
    if val.is_none() {
        return Ok(None);
    }
    let mut out = Vec::new();
    py_for_each_finite(val, "tool_calls", |entry| {
        out.push(extract_py_tool_call(py, &entry)?);
        Ok(())
    })?;
    Ok(Some(out))
}

fn extract_py_assistant_message(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> Result<AssistantMessage, LlmError> {
    let content = match py_get_present(py, obj, "content")? {
        None => None,
        Some(v) if v.is_none() => None,
        Some(v) => Some(
            v.extract::<String>()
                .map_err(|_| LlmError("content 必须是字符串或 None".into()))?,
        ),
    };
    let tool_calls = if let Some(v) = py_get_present(py, obj, "tool_calls")? {
        extract_py_tool_calls(py, &v)?
    } else if let Some(v) = py_get_present(py, obj, "toolCalls")? {
        extract_py_tool_calls(py, &v)?
    } else {
        None
    };
    Ok(AssistantMessage {
        content,
        tool_calls,
    })
}

/// 判断 Python 回调返回值是否显式包含顶层扁平字段（content / tool_calls / toolCalls）。
fn py_has_flat_reply_keys(py: Python<'_>, ret: &Bound<'_, PyAny>) -> Result<bool, LlmError> {
    for k in ["content", "tool_calls", "toolCalls"] {
        if py_has_key(py, ret, k)? {
            return Ok(true);
        }
    }
    Ok(false)
}

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime 构建失败")
});

// ── T2 逃生口：用户在 Python 里实现接口（非 OpenAI 兼容后端）──
// 数据全用 JSON 原生形状：messages=list[dict]、tools=list[dict]、图片=bytes，返回 dict。
// RUNTIME.block_on 在调用方线程上轮询，此处直接临时重取 GIL 执行同步回调，
// 保留调用方的 thread-local / ContextVar / sqlite3 等线程亲和对象兼容性。

/// 用户传入的实现 `chat(messages, tools) -> dict` 的对象。
struct PyChatClient {
    callable: Py<PyAny>,
}

#[async_trait::async_trait]
impl ChatClient for PyChatClient {
    async fn chat(&self, messages: &[Message], tools: &Value) -> Result<ChatResult, LlmError> {
        Python::attach(|py| {
            let msgs = pythonize(py, messages)
                .map_err(|e| LlmError(format!("messages 序列化失败: {e}")))?;
            let tools_obj =
                pythonize(py, tools).map_err(|e| LlmError(format!("tools 序列化失败: {e}")))?;
            let ret = self
                .callable
                .bind(py)
                .call1((msgs, tools_obj))
                .map_err(|e| LlmError(format!("Python chat 回调抛错: {e}")))?;
            if !py_is_obj(py, &ret) {
                return Err(LlmError(
                    "Python chat 回调返回必须是 mapping 或 dataclass".into(),
                ));
            }
            let usage = extract_py_usage(py, &ret)?;
            let finish_reason = if let Some(v) = py_get_present(py, &ret, "finish_reason")? {
                v.extract::<String>()
                    .map_err(|_| LlmError("finish_reason 必须是字符串".into()))?
            } else if let Some(v) = py_get_present(py, &ret, "finishReason")? {
                v.extract::<String>()
                    .map_err(|_| LlmError("finishReason 必须是字符串".into()))?
            } else {
                String::new()
            };
            let message = if py_has_flat_reply_keys(py, &ret)? {
                extract_py_assistant_message(py, &ret)?
            } else if let Some(msg) = py_get_present(py, &ret, "message")? {
                if msg.is_none() || !py_is_obj(py, &msg) {
                    return Err(LlmError(
                        "Python chat 回调 message 字段必须是 mapping 或 dataclass".into(),
                    ));
                }
                extract_py_assistant_message(py, &msg)?
            } else {
                AssistantMessage {
                    content: None,
                    tool_calls: None,
                }
            };
            Ok(ChatResult {
                message,
                finish_reason,
                usage,
            })
        })
    }
}

/// 用户传入的实现 `judge_split_table(img_a, img_b) -> dict` 与
/// `transcribe_table(img, cells_render) -> dict` 的对象。
struct PyVisionClient {
    callable: Py<PyAny>,
}

#[async_trait::async_trait]
impl VisionClient for PyVisionClient {
    async fn judge_split_table(
        &self,
        img_a: &[u8],
        img_b: &[u8],
    ) -> Result<SplitTableVerdict, LlmError> {
        Python::attach(|py| {
            let a = PyBytes::new(py, img_a);
            let b = PyBytes::new(py, img_b);
            let ret = self
                .callable
                .bind(py)
                .call_method1("judge_split_table", (a, b))
                .map_err(|e| LlmError(format!("Python judge_split_table 回调抛错: {e}")))?;
            if !py_is_obj(py, &ret) {
                return Err(LlmError(
                    "judge_split_table 返回必须是 mapping 或 dataclass".into(),
                ));
            }
            let usage = extract_py_usage(py, &ret)?;
            let verdict = py_get_required_str(py, &ret, "verdict", "judge_split_table")?;
            let reason = match py_get_present(py, &ret, "reason")? {
                Some(v) => v
                    .extract::<String>()
                    .map_err(|_| LlmError("judge_split_table.reason 必须是字符串".into()))?,
                None => String::new(),
            };
            VerdictDto {
                verdict,
                reason,
                usage: Some(UsageDto(usage)),
            }
            .into_verdict()
        })
    }

    async fn transcribe_table(
        &self,
        img: &[u8],
        cells_render: &str,
    ) -> Result<TableTranscription, LlmError> {
        Python::attach(|py| {
            let img_obj = PyBytes::new(py, img);
            let ret = self
                .callable
                .bind(py)
                .call_method1("transcribe_table", (img_obj, cells_render))
                .map_err(|e| LlmError(format!("Python transcribe_table 回调抛错: {e}")))?;
            if !py_is_obj(py, &ret) {
                return Err(LlmError(
                    "transcribe_table 返回必须是 mapping 或 dataclass".into(),
                ));
            }
            let usage = extract_py_usage(py, &ret)?;
            let mut cells = Vec::new();
            if let Some(cells_val) = py_get_present(py, &ret, "cells")? {
                py_for_each_finite(&cells_val, "transcribe_table.cells", |entry| {
                    if !py_is_obj(py, &entry) {
                        return Err(LlmError(
                            "transcribe_table.cells 元素必须是 mapping 或 dataclass".into(),
                        ));
                    }
                    let row = py_get_present(py, &entry, "row")?
                        .and_then(|v| py_as_plain_usize(&v))
                        .ok_or_else(|| LlmError("cell.row 必须是非负整数".into()))?;
                    let col = py_get_present(py, &entry, "col")?
                        .and_then(|v| py_as_plain_usize(&v))
                        .ok_or_else(|| LlmError("cell.col 必须是非负整数".into()))?;
                    let text = py_get_required_str(py, &entry, "text", "cell")?;
                    cells.push(CellDto { row, col, text });
                    Ok(())
                })?;
            }
            Ok(TranscribeDto {
                cells,
                usage: Some(UsageDto(usage)),
            }
            .into_transcription())
        })
    }
}

fn parse_items(items: &Bound<'_, PyAny>) -> PyResult<Vec<MineruItem>> {
    depythonize(items)
        .map_err(|e| PyValueError::new_err(format!("items 必须是 content_list（对象数组）: {e}")))
}

/// MinerU content_list 清洗。fail-open：任何异常原样返回输入（report.failOpen=true）。
///
/// 返回 dict：{ "items": [...], "provenance": [], "report": {...} }，
/// 字段与 TS/HTTP 版完全一致（camelCase report）。
#[pyfunction]
/// progress 可选：清洗阶段每轮迭代回调一次，参数是一个 dict
/// `{ "iterations", "maxIterations", "worklistRemaining", "inputSuspects" }`。
/// 回调在原生工作线程上调用（临时重新获取 GIL），实现应轻量；不传则零开销、
/// 行为与原先逐字节一致。
#[pyo3(signature = (items, *, sha256=None, max_iterations=None, concurrency=None, image_dir=None, fix_ocr_confusion=false, extra_confusion_pairs=None, rewrite_garbled_tables=false, degrade_garbled_tables=false, model_config=None, chat=None, vision=None, progress=None))]
#[allow(clippy::too_many_arguments)] // PyO3 keyword-only 参数面，逐项展开是接口本体
fn refine(
    py: Python<'_>,
    items: Bound<'_, PyAny>,
    sha256: Option<String>,
    max_iterations: Option<u64>,
    concurrency: Option<usize>,
    image_dir: Option<String>,
    fix_ocr_confusion: bool,
    extra_confusion_pairs: Option<Vec<String>>,
    rewrite_garbled_tables: bool,
    degrade_garbled_tables: bool,
    model_config: Option<Bound<'_, PyAny>>,
    chat: Option<Py<PyAny>>,
    vision: Option<Py<PyAny>>,
    progress: Option<Py<PyAny>>,
) -> PyResult<Py<PyAny>> {
    let items = parse_items(&items)?;
    // T1：配置驱动换模型（dict → ModelConfig，camelCase：provider/model/key/baseUrl）
    let model_config: Option<ModelConfig> = match model_config {
        Some(mc) => Some(
            depythonize(&mc)
                .map_err(|e| PyValueError::new_err(format!("model_config 配置非法: {e}")))?,
        ),
        None => None,
    };
    // T2：用户实现接口逃生口（比 model_config 优先级更高）
    let chat_client =
        chat.map(|callable| Arc::new(PyChatClient { callable }) as Arc<dyn ChatClient>);
    let vision_client =
        vision.map(|callable| Arc::new(PyVisionClient { callable }) as Arc<dyn VisionClient>);
    // Py<PyAny> 本身就是 Send + Sync + Clone 的引用计数句柄，直接 move 进闭包即可。
    let progress = progress.map(|callable| {
        Arc::new(move |p: Progress| {
            // 回调在 RUNTIME 线程上触发，此刻 GIL 已被 detach 释放——临时取回再调用 Python。
            Python::attach(|py| {
                if let Ok(obj) = pythonize(py, &p) {
                    let _ = callable.bind(py).call1((obj,)); // 回调抛错不打断清洗
                }
            });
        }) as mineru_refine_core::ProgressSink
    });
    let opts = RefineOptions {
        sha256,
        max_iterations,
        concurrency,
        image_dir: image_dir.map(Into::into),
        fix_ocr_confusion,
        extra_confusion_pairs: extra_confusion_pairs.unwrap_or_default(),
        rewrite_garbled_tables,
        degrade_garbled_tables,
        model_config,
        chat: chat_client,
        vision: vision_client,
        progress,
        ..RefineOptions::default()
    };
    let result = py.detach(|| RUNTIME.block_on(mineru_refine_core::refine(items, opts)));
    Ok(pythonize(py, &result)?.unbind())
}

/// items → full.md 文本（确定性重渲染，与 MinerU pipeline 拼接规则对齐）。
#[pyfunction]
fn render_markdown(items: Bound<'_, PyAny>) -> PyResult<String> {
    Ok(core_render_markdown(&parse_items(&items)?))
}

/// 探测器独立调用：返回疑点列表（kind/itemId/evidence/hasOp），不打 LLM。
#[pyfunction]
fn detect_suspects(py: Python<'_>, items: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let suspects = mineru_refine_core::detect_items(&parse_items(&items)?);
    Ok(pythonize(py, &suspects)?.unbind())
}

/// 测试/运维用：清空进程内缓存。
#[pyfunction]
fn clear_refine_cache() {
    mineru_refine_core::clear_refine_cache();
}

#[pymodule]
fn mineru_refine(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(refine, m)?)?;
    m.add_function(wrap_pyfunction!(render_markdown, m)?)?;
    m.add_function(wrap_pyfunction!(detect_suspects, m)?)?;
    m.add_function(wrap_pyfunction!(clear_refine_cache, m)?)?;
    m.add(
        "REFINE_LOGIC_VERSION",
        mineru_refine_core::REFINE_LOGIC_VERSION,
    )?;
    m.add("PROMPT_VERSION", mineru_refine_core::PROMPT_VERSION)?;
    m.add(
        "CONFUSION_PROMPT_VERSION",
        mineru_refine_core::CONFUSION_PROMPT_VERSION,
    )?;
    m.add(
        "GARBLED_PROMPT_VERSION",
        mineru_refine_core::GARBLED_PROMPT_VERSION,
    )?;
    m.add("DEGRADE_VERSION", mineru_refine_core::DEGRADE_VERSION)?;
    m.add("MODEL_ID", mineru_refine_core::MODEL_ID)?;
    Ok(())
}
