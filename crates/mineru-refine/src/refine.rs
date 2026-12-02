// 入口：refine(items, opts) -> RefineResult { items, provenance, report }。
// 收/发内存对象。fail-open：任何异常/LLM 不可用 → 原样返回输入 + 大声 log。
// 出口闸门：保真不变式 + 异常数单调 + 几何，任一不过 → fail-open。

use crate::agent_loop::{
    DEFAULT_CONCURRENCY, DEFAULT_MAX_ROUNDS, Logger, LoopOptions, ProgressSink, default_logger,
    run_loop, skipped_without_vision,
};
use crate::confusion::{
    CONFUSION_PROMPT_VERSION, ConfusionOutcome, ConfusionTable, fix_confusions,
};
use crate::detect::detect;
use crate::garbled::{GARBLED_PROMPT_VERSION, GarbledOutcome, rewrite_garbled_tables};
use crate::id::{assign_ids, strip_ids};
use crate::invariant::check_fidelity;
use crate::llm::{
    ChatClient, DeepSeekClient, ImageDirLoader, LlmError, LoadImage, QwenVlClient,
    SplitTableVerdict, TableTranscription, VisionClient,
};
use crate::mechanical::mechanical_clean;
use crate::types::{MineruItem, ProvenanceEntry, RefItem, RefineReport, RefineResult, WorkItem};
use futures::FutureExt;
use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

// 0.5：split_table 视觉裁决；0.6：拆表检测放宽到链式 + split_table 仅视觉裁决；
// 0.7：Rust 重写（逻辑对齐 0.6，实现换底）；
// 0.8：机械清洗 pass + 三个新探测器（missed_heading/trailing_marker/separated_caption）；
// 0.9：赘字/衍字删除（extra_char 探测器 + deleteChar op，全走 LLM 裁决）；
// 0.10：重度乱码表视觉重转写层（rewrite_garbled_tables，opt-in）;
// 0.11：矛盾决策守卫 + 兄弟组/同文 page_artifact 联合裁决 + dismiss 时序竞争守卫 + promote 层级锚点校正
// 0.12：机械清洗第 7 件 token 频率投票（mech:token_vote）+ caption_heading 探测器 +
//       extractCaption op + 乱码表降级兜底层（degrade_garbled_tables，opt-in）
// 0.13：caption_artifact 探测器（被吞进 table_caption 的页眉/页脚家具）+ dropCaption op +
//       两处 Qwen-VL 视觉裁决加 top_k:1 贪婪解码（钉死跨运行漂移，改变裁决产物）
// 0.14：配置驱动的多厂商 reasoning/vision 模型适配 + 模型身份缓存隔离
// 0.15：跨页合并乱码表多图降级与重转写跳过 + 表格 HTML 词法/thead 修复 + 同批冲突去重 +
//       llm_no_tool_call 轻推重试 + promote/demote 防震荡 + 百位中文编号 + 缓存维度补全
pub const REFINE_LOGIC_VERSION: &str = "0.15.0";
pub const PROMPT_VERSION: &str = "p10"; // p10：SYSTEM_PROMPT 补 dropCaption、drop 工具补 empty_table、无工具调用轻推重试
/// 默认文本裁决模型;运行时可被 `DEEPSEEK_MODEL` 覆盖(见 `cache_key_for`)。
pub const MODEL_ID: &str = crate::llm::DEEPSEEK_DEFAULT_MODEL;

#[derive(Default)]
pub struct RefineOptions {
    /// 源文件 SHA256；提供时启用进程内缓存
    pub sha256: Option<String>,
    /// 外层循环硬上限；不传则自适应（adaptive_max_iterations，随疑点数 48~512）
    pub max_iterations: Option<u64>,
    /// 并行裁决的疑点数（默认 8；1 = 严格串行）
    pub concurrency: Option<usize>,
    /// MinerU 产物目录：提供则构造 ImageDirLoader 启用视觉裁决（与 load_image 二选一）
    pub image_dir: Option<PathBuf>,
    /// 只读图片访问器。split_table 仅视觉裁决：提供时走 Qwen-VL（取不到图/视觉失败 →
    /// 搁置该疑点）；不提供 = 无视觉模型，split_table 整体跳过。任何情况下都不走文本路径做 mergeTable。
    pub load_image: Option<Arc<dyn LoadImage>>,
    /// 内部/测试用：注入 LLM 调用（默认 DeepSeek 裸 API）。
    pub chat: Option<Arc<dyn ChatClient>>,
    /// 内部/测试用：注入视觉裁决（默认 Qwen-VL 裸 API）。
    pub vision: Option<Arc<dyn VisionClient>>,
    /// T1 配置驱动换模型（见 docs/model-abstraction.md）。不注入 chat/vision 时生效：
    /// 有对应角色的 ProviderConfig → 走 genai 适配器（多厂商），否则回落 env 默认
    ///（DeepSeek/Qwen）。注入的 chat/vision 优先级更高（Rust 逃生口/测试 mock）。
    pub model_config: Option<crate::genai_llm::ModelConfig>,
    /// OCR 字符混淆修正层（opt-in）。开启后输出不再满足 C_out ⊆ C_in，
    /// 改为双契约：核心层只删不增 + 混淆层在准入名单内做稀疏一换一替换
    ///（每条进 report.confusionFixes 与 provenance，可审计可撤销）。
    pub fix_ocr_confusion: bool,
    /// 混淆准入名单的用户补充对：每项恰好 2 个不同字符（如 "0D" 表示 0↔D），
    /// 非法配置立即失败（fail-open + 大声 log），不静默吞。
    pub extra_confusion_pairs: Vec<String>,
    /// 重度乱码表的视觉重转写层（opt-in）。机械检测器（词典覆盖率塌方）选定目标，
    /// 视觉 LLM 对照 img_path 截图逐单元格重转写，闸门 + 全量 provenance，可程序化撤销。
    /// 开启时必须提供 image_dir/load_image（取表格截图），否则按配置错误 fail-open。
    pub rewrite_garbled_tables: bool,
    /// 乱码表降级兜底（opt-in，纯机械，不依赖 LLM/VL）。跑在重转写层之后：
    /// 仍判废（词典覆盖率塌方）且有 img_path 的表整项降级为 image
    /// （table_body 删除并进 removedSpans 留痕）。两层都开 = 先救、救不回再降。
    pub degrade_garbled_tables: bool,
    pub log: Option<Logger>,
    /// 可选进度回调（清洗阶段）。每轮迭代吐出一次 Progress，调用方折算成百分比/
    /// 「已处理 N / M 个待修点」。缺省 None 时行为与现状逐字节一致。
    /// 注意：进度只覆盖 run_loop 主循环；opt-in 的乱码重转写/混淆层不发进度。
    pub progress: Option<ProgressSink>,
}

/// maxIterations 的自适应默认值：随初始可处理疑点数走，固定常数对大文档必然截断。
/// 2× 给"修复解锁新疑点"留余量（实测大文档总工作量 ≈ 1.6× 初始疑点数：空壳 drop 后
/// 表格变相邻冒出新拆表对等），下限 48 保持小文档现状，上限 512 兜病态文档的成本。
/// 显式传 opts.max_iterations 时不走这里。
pub fn adaptive_max_iterations(actionable_suspects: usize) -> u64 {
    (2 * actionable_suspects as u64 + 16).clamp(48, 512)
}

// 缓存 key = sha256(源文件) + refineLogicVersion + model + promptVersion + 影响产物的运行维度
// 有界 LRU（上限 128 篇），防止常驻 HTTP server 无限膨胀 OOM。
const MAX_CACHE_ENTRIES: usize = 128;

struct LruCache {
    cap: usize,
    order: VecDeque<String>,
    map: HashMap<String, RefineResult>,
}

impl LruCache {
    fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            map: HashMap::with_capacity(cap),
        }
    }

    fn get(&mut self, key: &str) -> Option<RefineResult> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
        Some(val)
    }

    fn insert(&mut self, key: String, val: RefineResult) {
        if self.map.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.order.push_back(key.clone());
            self.map.insert(key, val);
            return;
        }
        while self.map.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    fn clear(&mut self) {
        self.order.clear();
        self.map.clear();
    }
}

static CACHE: LazyLock<Mutex<LruCache>> =
    LazyLock::new(|| Mutex::new(LruCache::new(MAX_CACHE_ENTRIES)));

fn lock_cache() -> MutexGuard<'static, LruCache> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn cache_key_for(sha256: &str) -> String {
    format!(
        "{sha256}:{REFINE_LOGIC_VERSION}:{}:{PROMPT_VERSION}",
        crate::llm::effective_deepseek_model()
    )
}

/// 含完整运行维度的缓存 key：模型配置/视觉开启与视觉模型/maxIterations/可选层 flag 与版本
/// 均会改变输出，必须进 key——否则配置不同的两次调用会互相污染缓存。
/// 全默认配置时与 `cache_key_for` 完全一致；补充对先排序，语义相同顺序不同命中同一份缓存。
pub fn cache_key_for_opts(sha256: &str, opts: &RefineOptions) -> String {
    // 换模型必须命中不同缓存：model_config 存在时用其模型身份替换掉 env 默认模型段。
    let mut key = match &opts.model_config {
        Some(mc) => format!(
            "{sha256}:{REFINE_LOGIC_VERSION}:{}:{PROMPT_VERSION}",
            mc.cache_identity()
        ),
        None => cache_key_for(sha256),
    };
    let has_vision = opts.image_dir.is_some() || opts.load_image.is_some();
    if has_vision {
        let explicit_vision = opts
            .model_config
            .as_ref()
            .and_then(|m| m.vision.as_ref())
            .is_some();
        if explicit_vision {
            key = format!("{key}:vision-on");
        } else {
            key = format!(
                "{key}:vision-on:{}",
                crate::llm::effective_qwen_vision_model()
            );
        }
    }
    if let Some(max_iter) = opts.max_iterations {
        key = format!("{key}:maxiter-{max_iter}");
    }
    let eff_conc = opts.concurrency.unwrap_or(DEFAULT_CONCURRENCY).max(1);
    if eff_conc != DEFAULT_CONCURRENCY {
        key = format!("{key}:conc-{eff_conc}");
    }
    if opts.fix_ocr_confusion {
        let mut pairs = opts.extra_confusion_pairs.clone();
        pairs.sort();
        key = format!(
            "{key}:confusion-{CONFUSION_PROMPT_VERSION}:{}",
            pairs.join(",")
        );
    }
    if opts.rewrite_garbled_tables {
        key = format!("{key}:garbled-{GARBLED_PROMPT_VERSION}");
    }
    if opts.degrade_garbled_tables {
        key = format!("{key}:degrade-{}", crate::garbled::DEGRADE_VERSION);
    }
    key
}

/// 测试/运维用：清空进程内缓存。
pub fn clear_refine_cache() {
    lock_cache().clear();
}

/// 存在因 LLM/视觉瞬态故障被搁置的疑点时不写入缓存，
/// 避免上游恢复后同 sha256 重试永远命中残缺结果。
fn should_cache_result(result: &RefineResult) -> bool {
    !result.report.fail_open
        && !result
            .report
            .dismissed_suspects
            .iter()
            .any(|d| matches!(d.reason.as_str(), "llm_error" | "vision_error"))
}

/// 按 `model_config.vision` 或环境变量构造默认视觉客户端（供核心与绑定层复用）。
pub fn build_default_vision(
    model_config: Option<&crate::genai_llm::ModelConfig>,
) -> Result<Arc<dyn VisionClient>, LlmError> {
    match model_config.and_then(|m| m.vision.as_ref()) {
        Some(vc) => crate::genai_llm::GenaiVision::new(vc).map(|v| v as Arc<dyn VisionClient>),
        None => QwenVlClient::from_env().map(|v| v as Arc<dyn VisionClient>),
    }
}

/// 视觉客户端不可用时的占位：每次调用都报构造期的错误（对齐 TS 行为——
/// 默认 judgeSplitTable 缺 key 在【调用时】才抛，被 try_vision_verdict 捕获 → 搁置 + log）。
struct UnavailableVision(String);

#[async_trait::async_trait]
impl VisionClient for UnavailableVision {
    async fn judge_split_table(&self, _: &[u8], _: &[u8]) -> Result<SplitTableVerdict, LlmError> {
        Err(LlmError(self.0.clone()))
    }

    async fn transcribe_table(&self, _: &[u8], _: &str) -> Result<TableTranscription, LlmError> {
        Err(LlmError(self.0.clone()))
    }
}

/// 0 疑点且未开启混淆层时的占位 ChatClient：loop 与混淆层都不会触达它，
/// 避免干净文档/空文档在未配置 DEEPSEEK_APIKEY 时误触发 fail-open。
struct UnreachableChat;

#[async_trait::async_trait]
impl ChatClient for UnreachableChat {
    async fn chat(
        &self,
        _: &[crate::llm::Message],
        _: &serde_json::Value,
    ) -> Result<crate::llm::ChatResult, LlmError> {
        Err(LlmError(
            "内部错误：0 疑点路径意外触发了文本 LLM 调用".into(),
        ))
    }
}

pub async fn refine(items: Vec<MineruItem>, opts: RefineOptions) -> RefineResult {
    let log: Logger = opts.log.clone().unwrap_or_else(default_logger);

    // fail-open 基准：输入的不可变快照
    let snapshot = items;

    let fail_open = |why: &str| -> RefineResult {
        log(&format!(
            "FAIL-OPEN：{why} —— 原样返回输入 {} 个 items",
            snapshot.len()
        ));
        RefineResult {
            items: snapshot.clone(),
            provenance: vec![],
            report: RefineReport {
                fail_open: true,
                fail_open_reason: Some(why.to_string()),
                ..RefineReport::default()
            },
        }
    };

    // 查缓存前先校验显式配置的模型参数：防止冷缓存 fail-open 拒绝的非法配置
    //（如 Basic Auth userinfo 与显式 key 冲突）在热缓存下误命中合法配置的结果。
    if opts.chat.is_none()
        && let Some(rc) = opts
            .model_config
            .as_ref()
            .and_then(|m| m.reasoning.as_ref())
        && let Err(e) = rc.validate()
    {
        return fail_open(&e.to_string());
    }
    let has_vision_loader = opts.image_dir.is_some() || opts.load_image.is_some();
    let vision_cfg_invalid = has_vision_loader
        && opts.vision.is_none()
        && opts
            .model_config
            .as_ref()
            .and_then(|m| m.vision.as_ref())
            .is_some_and(|vc| vc.validate().is_err());

    // 注入 chat/vision 逃生口或本次会使用视觉且视觉配置非法时禁用缓存：
    // 未传 image_dir/load_image 的纯文本调用不会构造视觉客户端，仍保持可缓存。
    let key = if opts.chat.is_some() || opts.vision.is_some() || vision_cfg_invalid {
        None
    } else {
        opts.sha256.as_ref().map(|s| cache_key_for_opts(s, &opts))
    };
    if let Some(k) = &key
        && let Some(hit) = lock_cache().get(k)
    {
        return hit;
    }

    let attempt = AssertUnwindSafe(refine_inner(&snapshot, &opts, &log))
        .catch_unwind()
        .await;
    match attempt {
        Ok(Ok(result)) => {
            if let Some(k) = key
                && should_cache_result(&result)
            {
                lock_cache().insert(k, result.clone());
            }
            result
        }
        Ok(Err(why)) => fail_open(&why),
        Err(panic) => {
            let msg = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "（无法还原的 panic）".into());
            fail_open(&format!("异常: {msg}"))
        }
    }
}

async fn refine_inner(
    snapshot: &[MineruItem],
    opts: &RefineOptions,
    log: &Logger,
) -> Result<RefineResult, String> {
    // 混淆层配置先验证（早抛）：配置错误不该烧掉任何 token 才暴露
    let confusion_table = if opts.fix_ocr_confusion {
        Some(
            ConfusionTable::build(&opts.extra_confusion_pairs)
                .map_err(|e| format!("extraConfusionPairs 配置非法: {e}"))?,
        )
    } else {
        None
    };

    let (mut ref_items, next_id) = assign_ids(snapshot);

    // 机械清洗 pass（确定性、自校验、不打 LLM）。先于基线快照执行：
    // 后续所有闸门（保真/异常数单调）都以清洗后的 items 为基准。
    let mech = mechanical_clean(&mut ref_items, log);

    let load_image: Option<Arc<dyn LoadImage>> = opts.load_image.clone().or_else(|| {
        opts.image_dir
            .as_ref()
            .map(|d| ImageDirLoader::new(d.clone()) as Arc<dyn LoadImage>)
    });
    let has_vision = load_image.is_some();

    // 重转写层配置先验证（早抛）：没有图片访问器就无从对照图像，是调用方配置错误
    if opts.rewrite_garbled_tables && !has_vision {
        return Err("rewriteGarbledTables 需要 imageDir 或 loadImage（取表格截图对照）".into());
    }

    // 无视觉模型时 split_table 整体跳过，不计入迭代预算，也不参与"异常数单调"闸门
    //（跳过的疑点原样留在输出里，按原计数会被误判为"修不动"触发 fail-open）
    let gate_countable =
        |w: &WorkItem| -> bool { w.has_op && !skipped_without_vision(w, has_vision) };
    let input_suspects = detect(&ref_items)
        .iter()
        .filter(|w| gate_countable(w))
        .count();
    let ref_before = ref_items.clone();

    let needs_chat = input_suspects > 0 || opts.fix_ocr_confusion;
    let chat: Arc<dyn ChatClient> = if needs_chat {
        match &opts.chat {
            Some(c) => c.clone(),
            None => match opts
                .model_config
                .as_ref()
                .and_then(|m| m.reasoning.as_ref())
            {
                Some(rc) => crate::genai_llm::GenaiChat::new(rc).map_err(|e| e.to_string())?,
                None => DeepSeekClient::from_env().map_err(|e| e.to_string())?,
            },
        }
    } else {
        opts.chat
            .clone()
            .unwrap_or_else(|| Arc::new(UnreachableChat))
    };
    let vision: Option<Arc<dyn VisionClient>> = match &opts.vision {
        Some(v) => Some(v.clone()),
        None if has_vision => Some(match build_default_vision(opts.model_config.as_ref()) {
            // 构造期错误（未知 provider 等）延后到调用时报——被 try_vision_verdict 吞成搁置，
            // 与 QwenVlClient::from_env 缺 key 的行为一致，不因配置错误直接 fail-open 整篇。
            Ok(v) => v,
            Err(e) => Arc::new(UnavailableVision(e.to_string())),
        }),
        None => None,
    };

    let loop_result = run_loop(
        ref_items,
        next_id,
        LoopOptions {
            max_iterations: opts
                .max_iterations
                .unwrap_or_else(|| adaptive_max_iterations(input_suspects)),
            max_rounds_per_suspect: DEFAULT_MAX_ROUNDS,
            concurrency: opts.concurrency.unwrap_or(DEFAULT_CONCURRENCY),
            chat: chat.clone(),
            load_image: load_image.clone(),
            vision: vision.clone(),
            log: log.clone(),
            progress: opts.progress.clone(),
            input_suspects,
        },
    )
    .await
    .map_err(|e| format!("异常: {e}"))?;

    // ── 出口闸门（合格判定）──
    check_fidelity(&ref_before, &loop_result.items, None)
        .map_err(|reason| format!("出口保真闸门不过: {reason}"))?;

    let output_suspects = detect(&loop_result.items)
        .iter()
        .filter(|w| gate_countable(w))
        .count();
    if output_suspects > input_suspects {
        return Err(format!(
            "异常数不单调: 输入 {input_suspects} → 输出 {output_suspects}"
        ));
    }

    // ── 乱码表视觉重转写层（opt-in）：出口闸门之后、混淆层之前运行——
    // 整表重转写先把废表救回，混淆层再在干净文本上做稀疏定点修正。
    let (items, garbled) = apply_garbled_layer(
        opts.rewrite_garbled_tables,
        loop_result.items,
        vision,
        load_image,
        opts.concurrency.unwrap_or(DEFAULT_CONCURRENCY),
        log,
    )
    .await;

    // ── 乱码表降级兜底（opt-in，纯机械）：重转写层之后——救回的表覆盖率已过阈值，
    // 自然跳过；仍判废且有图的表整项降级为 image。
    let mut items = items;
    let degrade = if opts.degrade_garbled_tables {
        crate::garbled::degrade_garbled_tables(&mut items, log)
    } else {
        crate::garbled::DegradeOutcome::default()
    };

    // ── 混淆修正层（opt-in）：出口闸门之后运行，核心承诺已经定格。
    let (items, confusion) = apply_confusion_layer(
        confusion_table,
        items,
        chat,
        opts.concurrency.unwrap_or(DEFAULT_CONCURRENCY),
        log,
    )
    .await;

    let mut token_usage = loop_result.token_usage;
    token_usage.prompt = token_usage
        .prompt
        .saturating_add(garbled.usage.prompt)
        .saturating_add(confusion.usage.prompt);
    token_usage.completion = token_usage
        .completion
        .saturating_add(garbled.usage.completion)
        .saturating_add(confusion.usage.completion);

    // 两层修复逐条登记 provenance（层只产出 fixes，溯源条目格式由编排层统一）
    let mut provenance: Vec<ProvenanceEntry> = garbled
        .fixes
        .iter()
        .map(|f| ProvenanceEntry {
            item_id: f.item_id.clone(),
            field: "table_body".into(),
            char_start: f.char_start,
            char_end: f.char_end,
            origin: "garbled_table".into(),
            op: "rewriteCell".into(),
            confidence: 1.0,
            note: Some(format!(
                "r{}c{}「{}」→「{}」",
                f.row, f.col, f.before, f.after
            )),
        })
        .collect();
    provenance.extend(confusion.fixes.iter().map(|f| ProvenanceEntry {
        item_id: f.item_id.clone(),
        field: f.field.clone(),
        char_start: f.char_offset,
        char_end: f.char_offset + 1,
        origin: "ocr_confusion".into(),
        op: "fixConfusion".into(),
        confidence: 1.0,
        note: Some(format!("「{}」→「{}」（{}）", f.before, f.after, f.note)),
    }));

    // 机械清洗的统计并入报告：opCounts 用 mech* 前缀区分，removedSpans 置于最前
    let mut op_counts = loop_result.op_counts;
    for (k, v) in mech.counts {
        *op_counts.entry(k).or_insert(0) += v;
    }
    let mut removed_spans = mech.removed_spans;
    removed_spans.extend(loop_result.removed_spans);
    removed_spans.extend(degrade.removed_spans);

    Ok(RefineResult {
        items: strip_ids(&items), // 出口剥除内部 ID（schema 透明）
        provenance,
        report: RefineReport {
            iterations: loop_result.iterations,
            op_counts,
            dismissed: loop_result.dismissed,
            dismissed_suspects: loop_result.dismissed_suspects,
            removed_spans,
            violations: loop_result.violations,
            token_usage,
            fail_open: false,
            fail_open_reason: None,
            confusion_fixes: confusion.fixes,
            confusion_rejected: confusion.rejected,
            confusion_observations: confusion.observations,
            table_rewrites: garbled.fixes,
            table_rewrite_rejected: garbled.rejected,
            table_rewrite_rejected_table_ids: garbled.rejected_table_ids,
            table_degraded: degrade.degraded,
        },
    })
}

/// 乱码表视觉重转写层（opt-in）。flag 关 → 原样直通；层内 panic → 丢弃整层、保留核心产物。
async fn apply_garbled_layer(
    enabled: bool,
    items: Vec<RefItem>,
    vision: Option<Arc<dyn VisionClient>>,
    load_image: Option<Arc<dyn LoadImage>>,
    concurrency: usize,
    log: &Logger,
) -> (Vec<RefItem>, GarbledOutcome) {
    if !enabled {
        return (items, GarbledOutcome::default());
    }
    // refine_inner 已早抛校验过 has_vision；这里的 expect 只兜内部不变量
    let vision = vision.expect("重转写层内部错误：vision 未构造");
    let load_image = load_image.expect("重转写层内部错误：load_image 未构造");

    // 进层前留快照：panic 时整层丢弃，原件返还
    let attempt = AssertUnwindSafe(rewrite_garbled_tables(
        items.clone(),
        vision,
        load_image,
        concurrency,
        log,
    ))
    .catch_unwind()
    .await;
    match attempt {
        Ok((fixed, outcome)) => (fixed, outcome),
        Err(_) => {
            log("重转写层异常 —— 丢弃本层全部结果，保留核心产物");
            (items, GarbledOutcome::default())
        }
    }
}

/// 混淆修正层（opt-in）。flag 关 → 原样直通；层内 panic → 丢弃整层、保留核心产物。
async fn apply_confusion_layer(
    table: Option<ConfusionTable>,
    items: Vec<RefItem>,
    chat: Arc<dyn ChatClient>,
    concurrency: usize,
    log: &Logger,
) -> (Vec<RefItem>, ConfusionOutcome) {
    let Some(table) = table else {
        return (items, ConfusionOutcome::default());
    };

    // 进层前留快照：panic 时整层丢弃，原件返还
    let attempt = AssertUnwindSafe(fix_confusions(
        items.clone(),
        chat,
        concurrency,
        &table,
        log,
    ))
    .catch_unwind()
    .await;
    match attempt {
        Ok((fixed, outcome)) => (fixed, outcome),
        Err(_) => {
            log("混淆层异常 —— 丢弃本层全部结果，保留核心产物");
            (items, ConfusionOutcome::default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_result(iterations: u64) -> RefineResult {
        RefineResult {
            items: vec![],
            provenance: vec![],
            report: RefineReport {
                iterations,
                ..RefineReport::default()
            },
        }
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_and_respects_cap() {
        let mut cache = LruCache::new(3);
        cache.insert("a".into(), dummy_result(1));
        cache.insert("b".into(), dummy_result(2));
        cache.insert("c".into(), dummy_result(3));
        // 命中 a，提升为最新；b 成为最久未用
        assert_eq!(cache.get("a").unwrap().report.iterations, 1);
        cache.insert("d".into(), dummy_result(4));
        assert!(cache.get("b").is_none());
        assert_eq!(cache.get("a").unwrap().report.iterations, 1);
        assert_eq!(cache.get("c").unwrap().report.iterations, 3);
        assert_eq!(cache.get("d").unwrap().report.iterations, 4);

        // 覆盖已有键不膨胀容量
        cache.insert("c".into(), dummy_result(30));
        assert_eq!(cache.map.len(), 3);
        assert_eq!(cache.order.len(), 3);
        assert_eq!(cache.get("c").unwrap().report.iterations, 30);

        // 超过默认上限 128 时严格封顶
        let mut big = LruCache::new(MAX_CACHE_ENTRIES);
        for i in 0..(MAX_CACHE_ENTRIES + 50) {
            big.insert(format!("k{i}"), dummy_result(i as u64));
        }
        assert_eq!(big.map.len(), MAX_CACHE_ENTRIES);
        assert_eq!(big.order.len(), MAX_CACHE_ENTRIES);
        assert!(big.get("k0").is_none());
        assert!(big.get(&format!("k{}", MAX_CACHE_ENTRIES + 49)).is_some());
    }

    #[test]
    fn transient_error_results_are_not_cached() {
        let mut clean = dummy_result(1);
        assert!(should_cache_result(&clean));

        clean
            .report
            .dismissed_suspects
            .push(crate::types::DismissedSuspect {
                kind: "pseudo_heading".into(),
                item_id: "it_0001".into(),
                reason: "llm_dismiss".into(),
                detail: "真标题".into(),
                evidence: String::new(),
            });
        assert!(should_cache_result(&clean));

        let mut llm_err = clean.clone();
        llm_err
            .report
            .dismissed_suspects
            .push(crate::types::DismissedSuspect {
                kind: "pseudo_heading".into(),
                item_id: "it_0002".into(),
                reason: "llm_error".into(),
                detail: "timeout".into(),
                evidence: String::new(),
            });
        assert!(!should_cache_result(&llm_err));

        let mut vis_err = clean;
        vis_err
            .report
            .dismissed_suspects
            .push(crate::types::DismissedSuspect {
                kind: "split_table".into(),
                item_id: "it_0003".into(),
                reason: "vision_error".into(),
                detail: "503".into(),
                evidence: String::new(),
            });
        assert!(!should_cache_result(&vis_err));
    }
}
