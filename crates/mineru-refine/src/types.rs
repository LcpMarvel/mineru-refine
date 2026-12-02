// 数据模型。MineruItem 镜像 MinerU content_list item 真实字段，
// 未知字段原样保留（schema 透明性）——底层就是 preserve_order 的 JSON 对象，
// 键序、未知字段与 JS 对象语义完全一致。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// MinerU content_list 的单个 item：保序 JSON 对象 + 类型化访问器。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MineruItem(pub Map<String, Value>);

impl MineruItem {
    pub fn item_type(&self) -> &str {
        self.0.get("type").and_then(Value::as_str).unwrap_or("")
    }

    pub fn text(&self) -> Option<&str> {
        self.0.get("text").and_then(Value::as_str)
    }

    pub fn text_level(&self) -> Option<i64> {
        self.0.get("text_level").and_then(Value::as_i64)
    }

    pub fn page_idx(&self) -> Option<i64> {
        self.0.get("page_idx").and_then(Value::as_i64)
    }

    pub fn table_body(&self) -> Option<&str> {
        self.0.get("table_body").and_then(Value::as_str)
    }

    pub fn img_path(&self) -> Option<&str> {
        self.0.get("img_path").and_then(Value::as_str)
    }

    /// 字符串数组字段（list_items / table_caption / …）：仅当字段是数组时返回，
    /// 数组内非字符串元素被忽略（真实数据全是字符串）。
    pub fn str_array(&self, key: &str) -> Option<Vec<&str>> {
        self.0
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
    }

    /// 该字段是否为数组（不要求元素是字符串）。
    pub fn is_array(&self, key: &str) -> bool {
        self.0.get(key).map(Value::is_array).unwrap_or(false)
    }

    pub fn bbox(&self) -> Option<[f64; 4]> {
        let arr = self.0.get("bbox")?.as_array()?;
        if arr.len() != 4 {
            return None;
        }
        let mut out = [0.0; 4];
        for (i, v) in arr.iter().enumerate() {
            let n = v.as_f64()?;
            if !n.is_finite() {
                return None;
            }
            out[i] = n;
        }
        Some(out)
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.0.insert(key.to_string(), value);
    }

    pub fn remove(&mut self, key: &str) {
        self.0.shift_remove(key);
    }
}

/// 跨页合并表的原始单页来源记录（内部状态，出口剥除）。
/// 用于在降级兜底时把跨页合并表无损拆回各页独立图片项（避免丢失后续页截图），
/// 同时让视觉重转写层识别多页合并表并跳过单图转写。
#[derive(Clone, Debug, PartialEq)]
pub struct MergedTableSource {
    pub img_path: String,
    pub page_idx: Option<i64>,
    pub bbox: Option<Value>,
    /// 跨页合并前夹在本来源页与前一来源页之间的页面家具 ID（按原文档序），
    /// 降级拆回多图时用于把家具还原回各自原本的页间位置，保持 content_list 页序。
    pub preceding_furniture_ids: Vec<String>,
}

/// 内部表示：item + 稳定 ID。ID 与 merged_sources 在出口前剥除，绝不进输出 schema。
#[derive(Clone, Debug)]
pub struct RefItem {
    pub id: String,
    pub item: MineruItem,
    /// 经 mergeTable 合并而来的所有来源页（单页原始表为空）。
    pub merged_sources: Vec<MergedTableSource>,
}

/// MinerU 已正确分类的"页面家具"：不是 quirk、不进 worklist；
/// 跨页连续性判断/merge 时可跳过。
pub const PAGE_FURNITURE_TYPES: [&str; 3] = ["page_number", "header", "footer"];

pub fn is_page_furniture(item_type: &str) -> bool {
    PAGE_FURNITURE_TYPES.contains(&item_type)
}

// ── 探测器疑点 ──

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspectKind {
    // 可处理（有对应 op）
    PseudoHeading,
    CrossPageBreak,
    GiantBlock,
    PageArtifact,
    ResidualMarkup,
    /// 跨页两个有体表格 → mergeTable / dismiss
    SplitTable,
    /// 跨页相邻两个列表 → mergeList / dismiss
    SplitList,
    /// 零内容空壳表（MinerU 自行跨页合并后留下的占位）→ drop
    EmptyTable,
    /// 同级编号兄弟是标题而本块是正文（漏标标题）→ promote / dismiss
    MissedHeading,
    /// 段尾粘连了「[相关文件]」类节标记 → split / dismiss
    TrailingMarker,
    /// 小节标题被 MinerU 吞进 table_caption（渲染成 caption 行，貌似漏 promote）
    /// → extractCaption / dismiss
    CaptionHeading,
    /// 页眉/页脚家具被 MinerU 吞进 table_caption（同文已在别处被正确分类为 header/footer，
    /// 或全文高频重复）。渲染器会输出 caption → 残留 → dropCaption / dismiss
    CaptionArtifact,
    /// caption 与其表格之间隔了一个标题块（跨页/排版错序）→ reorder / dismiss
    SeparatedCaption,
    /// 疑似 OCR 赘字/衍字（功能词叠字/孤立偏旁，机械层拿不准的）→ deleteChar / dismiss
    ExtraChar,
    // 只标记、无 op（标记后不做处理）
    CaptionIssue,
}

impl SuspectKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SuspectKind::PseudoHeading => "pseudo_heading",
            SuspectKind::CrossPageBreak => "cross_page_break",
            SuspectKind::GiantBlock => "giant_block",
            SuspectKind::PageArtifact => "page_artifact",
            SuspectKind::ResidualMarkup => "residual_markup",
            SuspectKind::SplitTable => "split_table",
            SuspectKind::SplitList => "split_list",
            SuspectKind::EmptyTable => "empty_table",
            SuspectKind::MissedHeading => "missed_heading",
            SuspectKind::TrailingMarker => "trailing_marker",
            SuspectKind::CaptionHeading => "caption_heading",
            SuspectKind::CaptionArtifact => "caption_artifact",
            SuspectKind::SeparatedCaption => "separated_caption",
            SuspectKind::ExtraChar => "extra_char",
            SuspectKind::CaptionIssue => "caption_issue",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkItem {
    pub kind: SuspectKind,
    #[serde(rename = "itemId")]
    pub item_id: String,
    pub evidence: String,
    #[serde(rename = "hasOp")]
    pub has_op: bool,
}

// ── op 调用。参数一律稳定 ID，不用 index ──

/// extractCaption 抽出块相对表格的落位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractPosition {
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StripPattern {
    MdLink,
    LatexDollar,
    LatexBlock,
    LatexCommand,
    EscapedDollar,
    HtmlTag,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum OpCall {
    Merge {
        id_a: String,
        id_b: String,
    },
    Split {
        id: String,
        offset: i64,
    },
    Demote {
        id: String,
    },
    Promote {
        id: String,
        level: i64,
    },
    Reorder {
        ids_in_order: Vec<String>,
    },
    Drop {
        id: String,
    },
    Strip {
        id: String,
        pattern: StripPattern,
    },
    /// 删除 text 中 offset 处的单个衍字（仅限 extrachar 白名单：功能词叠字/孤立偏旁）
    DeleteChar {
        id: String,
        offset: i64,
    },
    MergeTable {
        id_a: String,
        id_b: String,
    },
    MergeList {
        id_a: String,
        id_b: String,
        join_seam: Option<bool>,
    },
    /// 把被 MinerU 吞进 table_caption 的小节标题抽出为独立 text 块，
    /// 插在表格前/后（level 给则直接设 text_level）。字符纯移动，不增不删。
    ExtractCaption {
        id: String,
        caption_index: i64,
        position: ExtractPosition,
        level: Option<i64>,
    },
    /// 删掉 table_caption 数组里的某一条（被吞进 caption 的页眉/页脚家具）。
    /// 纯削减：表格本体与其余 caption 原序保留，留痕于 removedSpans。
    DropCaption {
        id: String,
        caption_index: i64,
    },
}

impl OpCall {
    pub fn op_name(&self) -> &'static str {
        match self {
            OpCall::Merge { .. } => "merge",
            OpCall::Split { .. } => "split",
            OpCall::Demote { .. } => "demote",
            OpCall::Promote { .. } => "promote",
            OpCall::Reorder { .. } => "reorder",
            OpCall::Drop { .. } => "drop",
            OpCall::Strip { .. } => "strip",
            OpCall::DeleteChar { .. } => "deleteChar",
            OpCall::MergeTable { .. } => "mergeTable",
            OpCall::MergeList { .. } => "mergeList",
            OpCall::ExtractCaption { .. } => "extractCaption",
            OpCall::DropCaption { .. } => "dropCaption",
        }
    }
}

// ── 混淆修正（opt-in，fix_ocr_confusion=true 才会出现）──

/// 混淆层落地的一条字符替换。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfusionFix {
    pub item_id: String,
    /// "text" / "list_items[2]" / "table_caption[0]"
    pub field: String,
    /// 字符（非字节）偏移
    pub char_offset: usize,
    pub before: String,
    pub after: String,
    /// "table"（混淆表内直接落地）| "second_opinion"（表外、二次裁决通过）
    pub source: String,
    /// LLM 给的裁决依据
    pub note: String,
}

// ── 乱码表视觉重转写（opt-in，rewrite_garbled_tables=true 才会出现）──

/// 重转写层落地的一条整单元格替换。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableCellRewrite {
    pub item_id: String,
    /// HTML 行列号（0 起，按 `<tr>`/`<td>` 计数，不解析 rowspan/colspan）
    pub row: usize,
    pub col: usize,
    /// 原单元格内层 HTML（撤销凭据：写回该区间即可还原）
    pub before: String,
    /// 落地后的内层 HTML（重转写文本，`&` 已转义）
    pub after: String,
    /// after 在新 table_body 中的字符区间
    pub char_start: usize,
    pub char_end: usize,
}

// ── provenance（默认纯削减不加字、恒为空；混淆层开启时记录其每条替换）──

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenanceEntry {
    pub item_id: String,
    pub field: String,
    pub char_start: usize,
    pub char_end: usize,
    pub origin: String,
    pub op: String,
    pub confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemovedSpan {
    #[serde(rename = "itemId")]
    pub item_id: String,
    pub text: String,
    pub reason: String,
}

/// 一条被搁置/驳回（未落任何 op）的疑点明细。`dismissed` 计数的逐条展开，
/// 用于离线复盘「为什么没修」并据此调探测器/prompt。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismissedSuspect {
    /// 探测器类别，如 "missed_heading"
    pub kind: String,
    pub item_id: String,
    /// 搁置类别：llm_dismiss（LLM 主动判误报）/ max_rounds_exhausted（轮数耗尽）/
    /// vision_unavailable（split_table 无图/无视觉客户端）/ vision_error（视觉接口调用失败）/
    /// vision_op_rejected（视觉判 merge 但 op 被拒）/ llm_no_tool_call（LLM 未给工具调用）/
    /// llm_error（LLM 调用重试耗尽）
    pub reason: String,
    /// 自由文本依据：llm_dismiss 时是 LLM 给的一句话理由，llm_error 时是错误信息；
    /// 其余类别可能为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// 探测器原始证据串（探测时记录的疑点依据），便于不回看输入即可复盘。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
}

// ── 报告 ──

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefineReport {
    pub iterations: u64,
    /// BTreeMap：序列化键序确定（幂等输出逐字节可比）。
    pub op_counts: BTreeMap<String, u64>,
    pub dismissed: u64,
    /// `dismissed` 计数的逐条明细（kind/item/类别/理由/证据）。关 flag 无关，恒输出；
    /// 无搁置时缺省，序列化与旧版逐字节兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_suspects: Vec<DismissedSuspect>,
    pub removed_spans: Vec<RemovedSpan>,
    /// 保真闸回滚次数
    pub violations: u64,
    pub token_usage: TokenUsage,
    pub fail_open: bool,
    /// fail_open=true 时的可读触发原因（如缺少 API key、出口闸门不过、配置非法等）；
    /// 正常完成（fail_open=false）时恒为 None 并省略序列化，与旧版输出逐字节兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail_open_reason: Option<String>,
    // 混淆层（fix_ocr_confusion）产物。关 flag 时恒缺省，序列化输出与旧版逐字节兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confusion_fixes: Vec<ConfusionFix>,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub confusion_rejected: u64,
    /// LLM 在裁决中顺带观察到的表外 OCR 质量问题（只记录，从未被应用）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confusion_observations: Vec<String>,
    // 乱码表视觉重转写层（rewrite_garbled_tables）产物。关 flag 时恒缺省，
    // 序列化输出与旧版逐字节兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_rewrites: Vec<TableCellRewrite>,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub table_rewrite_rejected: u64,
    /// 有提案被驳回（已尽力但仍可能低质）的乱码表 item_id 列表，供逐表人工核对定位。
    /// 关 flag 时恒空，序列化与旧版逐字节兼容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_rewrite_rejected_table_ids: Vec<String>,
    /// 降级层（degrade_garbled_tables）降级为图片的表数。关 flag 时恒缺省。
    /// 每张降级表在 removedSpans 各有一条留痕（reason=garbled:degrade_to_image）。
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub table_degraded: u64,
}

fn u64_is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RefineResult {
    pub items: Vec<MineruItem>,
    pub provenance: Vec<ProvenanceEntry>,
    pub report: RefineReport,
}
