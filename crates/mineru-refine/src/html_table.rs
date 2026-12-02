// 共享 HTML 表格词法/正则件与通用文本辅助函数。
// 统一 garbled / confusion / mechanical / detect / invariant / ops / agent_loop 的底层定义，
// 避免多份副本各自漂移（如 `(?i)<t[dh]` 误匹配 `<thead>`、盲扫 `<` 吞掉 `误差 < 5%`）。

use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// `<tr>…</tr>` 表格行正则（排除 `<track>` 等前缀碰撞；MinerU 表格不嵌套）。
pub(crate) static TR_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<tr(?:\s[^>]*)?>[\s\S]*?</tr>").expect("TR_ROW 正则非法"));

/// 单元格匹配正则：`<td>…</td>` / `<th>…</th>`（严格边界，绝不把 `<thead>` 误当 `<th>`）。
pub(crate) static TD_TH_CELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<t[dh](?:\s[^>]*)?>)([\s\S]*?)(</t[dh]>)").expect("TD_TH_CELL 正则非法")
});

/// 单元格起始标签正则（计数列数用，排除 `<thead>`）。
pub(crate) static TD_TH_OPEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<t[dh](?:[\s/>]|$)").expect("TD_TH_OPEN 正则非法"));

/// 已知 HTML 标签白名单正则：只认常见 HTML 标签名，避免误伤正文里的 `<表单编号 …>` 引用。
pub(crate) static KNOWN_HTML_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)</?(?:br|hr|b|i|u|s|em|strong|sub|sup|span|div|p|a|img|font|center|small|big|del|ins|mark|code|pre|table|tbody|thead|tr|td|th)(?:\s[^<>]*)?/?>",
    )
    .expect("KNOWN_HTML_TAG 正则非法")
});

/// 句末标点（含分号/省略号，允许尾随空白）。
pub(crate) static SENTENCE_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[。．.!！?？;；…]\s*$").expect("SENTENCE_END 正则非法"));

/// 基本 CJK 统一汉字区判定。
pub(crate) fn is_hanzi(c: char) -> bool {
    matches!(c, '\u{4e00}'..='\u{9fff}')
}

/// 取前 `n` 个 Unicode 字符组成的子串。
pub(crate) fn char_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 英文断词处补一个空格（空白符在保真白名单内，不计入 C 比对）；中文直接拼。
pub(crate) fn glue_for(head: &str, tail: &str) -> &'static str {
    let head_ok = head
        .chars()
        .last()
        .map(|c| c.is_ascii_alphanumeric() || c == ',' || c == ';')
        .unwrap_or(false);
    let tail_ok = tail
        .chars()
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false);
    if head_ok && tail_ok { " " } else { "" }
}

/// 表格 HTML 词法 token。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HtmlToken {
    /// HTML 标签：字符区间 `[open, close]`（含 `<` 与 `>`），`name` 为小写标签名（如 `"td"`、`"/td"`、`"thead"`）。
    Tag {
        open: usize,
        close: usize,
        name: String,
        self_closing: bool,
    },
    /// 连续文本片段：字符区间 `[start, end)`（保留正文里的未转义 `<`，如 `误差 < 5%`）。
    Text { start: usize, end: usize },
}

/// 扫描提示：按精确字符偏移记录已知无法闭合的边界，并记忆已失败的 `(AttrName起始下标, mode)` 状态，
/// 保证任意畸形 HTML（含重复引号交错片段 `<td a=' " x=n' b=" `）保持严格 O(N) 线性时间，
/// 且绝不误伤偏移之前仍可能存在的合法标签（如 `<td>x<a title="</td><td>y</td>"` 里的后续 `</td>`/`<td>`）。
#[derive(Default)]
struct ScanHint {
    no_comment_close_from: Option<usize>,
    no_gt_from: Option<usize>,
    no_double_quote_from: Option<usize>,
    no_single_quote_from: Option<usize>,
    /// 已证明无法闭合的属性起始状态 `(attr_start_idx, mode)`（`mode` 编码 `(is_custom_open, is_closing, is_table_tag, validity_state)`）；
    /// 仅在某次扫描于引号属性值内跨过后续 `<` 候选时才写入，避免简单重复畸形片段 `<td x ` 产生无谓内存增长。
    failed_attr_start: HashSet<(usize, u8)>,
}

impl ScanHint {
    fn mark_min(slot: &mut Option<usize>, pos: usize) {
        *slot = Some(slot.map_or(pos, |old| old.min(pos)));
    }
}

/// HTML5 规范定义的 ASCII 语法空白符（不含 `\u{00A0}` 不间断空格与 `\u{3000}` 全角空格）。
fn is_html_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C')
}

fn eq_ascii_ci(chars: &[char], target: &str) -> bool {
    chars.len() == target.len()
        && chars
            .iter()
            .zip(target.bytes())
            .all(|(&c, b)| c.is_ascii() && (c as u8).eq_ignore_ascii_case(&b))
}

fn is_table_structure_tag(name: &[char]) -> bool {
    matches!(name.len(), 2 | 3 | 5 | 7 | 8)
        && (eq_ascii_ci(name, "td")
            || eq_ascii_ci(name, "th")
            || eq_ascii_ci(name, "tr")
            || eq_ascii_ci(name, "col")
            || eq_ascii_ci(name, "table")
            || eq_ascii_ci(name, "thead")
            || eq_ascii_ci(name, "tbody")
            || eq_ascii_ci(name, "tfoot")
            || eq_ascii_ci(name, "caption")
            || eq_ascii_ci(name, "colgroup"))
}

fn is_standard_tag_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | ':')
}

/// WHATWG HTML5 PotentialCustomElementName（PCENChar）的非 ASCII 合法码位区间。
fn is_pcen_non_ascii(c: char) -> bool {
    matches!(
        c,
        '\u{00B7}'
            | '\u{00C0}'..='\u{00D6}'
            | '\u{00D8}'..='\u{00F6}'
            | '\u{00F8}'..='\u{037D}'
            | '\u{037F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{203F}'..='\u{2040}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

/// HTML5 自定义元素（须含 `-`）额外允许的标签名字符：`_`、`.` 及 PCEN 合法的 Unicode 字母/数字/组合标记/连接符/破折号/中点/连接控制符（`U+200C`/`U+200D`）
/// （同时排除 `，`、`。`、`…` 等正文标点，避免把 `x<a-b，c>0` 或无连字符的 `x<y_1>0` 误判为标签）。
fn is_custom_tag_name_char(c: char) -> bool {
    matches!(c, '_' | '.')
        || (!c.is_ascii() && is_pcen_non_ascii(c) && is_bare_data_attr_suffix_char(c))
}

fn is_tag_name_char(c: char) -> bool {
    is_standard_tag_name_char(c) || is_custom_tag_name_char(c)
}

/// HTML5 规范的合法属性名字符（排除 HTML ASCII 空白、控制符、引号与标签边界符号）。
fn is_html_attr_name_char(c: char) -> bool {
    !is_html_whitespace(c) && !c.is_control() && !matches!(c, '/' | '>' | '<' | '=' | '"' | '\'')
}

fn is_strict_ascii_attr_start(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '_' | ':')
}

fn is_strict_ascii_attr_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.')
}

/// `data-*` 裸属性非 ASCII 后缀允许的附加字符：
/// Unicode 组合标记（`\p{M}`，覆盖天城文元音附标、NFD 变音符等）、连接符/破折号（`\p{Pc}` / `\p{Pd}`）与中点分隔符（`·` / `・` / `･`）；
/// 排除省略号（`…`/`⋯`/`︙`/`⋮`）等其余标点与数学符号。
static BARE_DATA_NON_ASCII_EXTRA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\p{M}\p{Pc}\p{Pd}·・･]$").expect("BARE_DATA_NON_ASCII_EXTRA 正则非法")
});

fn is_bare_data_attr_suffix_char(c: char) -> bool {
    if is_strict_ascii_attr_char(c) || c.is_alphanumeric() || matches!(c, '\u{200C}' | '\u{200D}') {
        return true;
    }
    if c.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 4];
    BARE_DATA_NON_ASCII_EXTRA.is_match(c.encode_utf8(&mut buf))
}

fn has_data_prefix(attr: &[char]) -> bool {
    attr.len() >= 5
        && attr[0].eq_ignore_ascii_case(&'d')
        && attr[1].eq_ignore_ascii_case(&'a')
        && attr[2].eq_ignore_ascii_case(&'t')
        && attr[3].eq_ignore_ascii_case(&'a')
        && attr[4] == '-'
}

/// 无 `=` 裸属性合法性校验：
/// - 严格 ASCII 标识符（如 `nowrap`、`disabled`、`aria-hidden`、`xml:lang`、`_`）；
/// - 或 `data-*` 形态的自定义数据属性（如 `<td data-列>`、`<td data-नाम>`、`<span data-cafe\u{0301}>`、`<td data-項目・番号>`）：
///   后缀须至少含一个字母/数字，且每个字符均为严格 ASCII 属性字符、Unicode 字母/数字、组合标记（`\p{M}`）、连接符/破折号（`\p{Pc}`/`\p{Pd}`）或中点分隔符。
///
/// 显式赋值（带 `=`）仍放行任意合法 Unicode 属性名（如 `<time data-日期="2026-12-02">`），
/// 同时拦住 OCR 正文里形似标签的比较式与占位符（如 `t<tr 且 t>0`、`x<y + 1>0`、`Use <td data-…> for metadata`、`Use <td data-列名︙> for metadata`）。
fn is_valid_bare_attr(attr: &[char]) -> bool {
    let Some((&first, rest)) = attr.split_first() else {
        return false;
    };
    if is_strict_ascii_attr_start(first) && rest.iter().all(|&c| is_strict_ascii_attr_char(c)) {
        return true;
    }
    if attr.len() <= 5 || !has_data_prefix(attr) {
        return false;
    }
    let suffix = &attr[5..];
    suffix.iter().all(|&c| is_bare_data_attr_suffix_char(c))
        && suffix.iter().any(|c| c.is_alphanumeric())
}

/// 表格标签缺失属性值（如 `<td rowspan=>`、`<td _=>`、`<td 列名=>`、`<td data-温度℃=>`）时的属性名合法性校验：
/// - `data-*` 走 `is_valid_assigned_data_attr`（放行 `data-温度℃=` 等合法 Unicode，拦住 `data-…=` / `data-...=` / `data-···=` 占位符）；
/// - 其余优先沿用 `is_valid_bare_attr`（覆盖所有严格 ASCII 属性名含 `_`），
///   或须以 ASCII 合法首字符/Unicode 字母数字开头且主体仅含合法标识符字符。
fn is_valid_empty_assigned_attr(attr: &[char]) -> bool {
    if has_data_prefix(attr) {
        return is_valid_assigned_data_attr(attr);
    }
    if is_valid_bare_attr(attr) {
        return true;
    }
    let Some((&first, _)) = attr.split_first() else {
        return false;
    };
    let valid_start = if first.is_ascii() {
        is_strict_ascii_attr_start(first)
    } else {
        first.is_alphanumeric()
    };
    valid_start
        && attr.iter().all(|&c| is_bare_data_attr_suffix_char(c))
        && attr.iter().any(|c| c.is_alphanumeric())
}

fn is_dot_placeholder(slice: &[char]) -> bool {
    slice.len() >= 2 && slice.iter().all(|&c| matches!(c, '.' | '·' | '・' | '･'))
}

/// 校验带 `=` 赋值的 `data-*` 属性名（如 `data-col1=2`、`data-_=`、`data-温度℃=20`、`data-range-1..5=3`）：
/// 放行任意合法 Unicode 及 `_`/`:` 后缀，仅拦截空后缀、省略号/纯点号占位符（`…`/`⋯`/`︙`/`⋮`/`...`/`..`/`···`）及纯符号占位符。
fn is_valid_assigned_data_attr(attr: &[char]) -> bool {
    if attr.len() <= 5 || !has_data_prefix(attr) {
        return false;
    }
    let suffix = &attr[5..];
    !suffix.iter().any(|&c| matches!(c, '…' | '⋯' | '︙' | '⋮'))
        && !suffix.windows(3).any(|w| w == ['.', '.', '.'])
        && !is_dot_placeholder(suffix)
        && suffix
            .iter()
            .any(|&c| c.is_alphanumeric() || matches!(c, '_' | ':'))
}

/// 闭合标签上的残留属性校验：按 HTML5 容错放行任意可恢复属性名（如 `</td 隐藏 title="<td>">`、`</td -label title="<td>">`、`</td data-range-1..5 title="<td>">`、`</td ±>`），
/// 仅拦截明显占位符形态（含 `…`/`⋯`/`︙`/`⋮`/`...` 省略号、纯点号/中点占位符如 `..`/`···`/`data-..`/`data-···`，或未通过后缀校验的 `data-*`）。
fn is_valid_closing_attr(attr: &[char]) -> bool {
    if attr.is_empty()
        || attr.iter().any(|&c| matches!(c, '…' | '⋯' | '︙' | '⋮'))
        || attr.windows(3).any(|w| w == ['.', '.', '.'])
        || is_dot_placeholder(attr)
    {
        return false;
    }
    if has_data_prefix(attr) {
        if is_dot_placeholder(&attr[5..]) {
            return false;
        }
        return is_valid_bare_attr(attr);
    }
    true
}

fn is_deferrable_open_bare_attr(attr: &[char]) -> bool {
    is_valid_closing_attr(attr) && attr.iter().any(|c| c.is_alphanumeric())
}

/// 可作为强 HTML 属性证据的无引号/缺值属性名（用于区分真实 HTML 标签与 OCR 数学比较式）：
/// - 带 `=` 赋值的合法 `data-*` 属性（含 `data-_=`、`data-温度℃=20`、`data-col1=2`，拦住 `data-…=` / `data-...=` / `data-···=`）；
/// - 合法 ASCII/Unicode 属性标识符（含 `-`/`:`/`_` 分段、框架简写 `@`/`:` 及带 `-`/`:` 指令的点号修饰符，如 `colspan=2`、`rowspan=`、
///   `inputmode=numeric`、`onclick=toggle()`、`v-on:click.stop=toggle`、`列名=温度`、`数据-1=2`）：
///   各分段非空，纯 ASCII 分段须至少含一段长度 ≥ 3（或 `id`/`is`）的纯字母词，含非 ASCII 分段须至少含 2 个字母字符，
///   从而拦住单字母/双字母/下标/算式赋值（`u=v`、`α=0`、`u=>0`、`x1=y1`、`x_1=0`、`dx=0`、`a-b=0`、`α-β=0`、`a-=1`、`fig.1=2`）。
fn is_strong_unquoted_attr_name(attr: &[char]) -> bool {
    if has_data_prefix(attr) {
        return is_valid_assigned_data_attr(attr);
    }
    let (has_shorthand, body) = match attr.split_first() {
        Some((&('@' | ':'), rest)) if !rest.is_empty() => (true, rest),
        _ => (false, attr),
    };
    if body.len() < 2
        || !body[0].is_alphabetic()
        || body.iter().any(|&c| matches!(c, '…' | '⋯' | '︙' | '⋮'))
        || body.windows(3).any(|w| w == ['.', '.', '.'])
        || is_dot_placeholder(body)
    {
        return false;
    }
    let allows_dot_modifier = has_shorthand || body.iter().any(|&c| matches!(c, '-' | ':'));
    let mut has_strong_seg = false;
    for seg in body.split(|&c| matches!(c, '-' | ':' | '_') || (allows_dot_modifier && c == '.')) {
        if seg.is_empty() {
            return false;
        }
        if seg.iter().all(|c| c.is_ascii_alphanumeric()) {
            if seg.iter().all(|c| c.is_ascii_alphabetic())
                && (seg.len() >= 3 || eq_ascii_ci(seg, "id") || eq_ascii_ci(seg, "is"))
            {
                has_strong_seg = true;
            }
        } else if seg.iter().any(|c| !c.is_ascii())
            && seg.iter().all(|&c| is_bare_data_attr_suffix_char(c))
        {
            if seg.iter().filter(|c| c.is_alphabetic()).count() >= 2 {
                has_strong_seg = true;
            }
        } else {
            return false;
        }
    }
    has_strong_seg
}

fn encode_attr_memo_mode(
    is_custom_open: bool,
    is_closing: bool,
    is_table_tag: bool,
    has_strong_attr: bool,
    has_suspect_bare_attr: bool,
) -> u8 {
    let validity_state = if has_strong_attr {
        0u8
    } else if has_suspect_bare_attr {
        2u8
    } else {
        1u8
    };
    (u8::from(is_custom_open) << 4)
        | (u8::from(is_closing) << 3)
        | (u8::from(is_table_tag) << 2)
        | validity_state
}
/// HTML5 表格单元格与行组作用域追踪器（供 `garbled`、`confusion` 与自定义标签配对统一复用）。
/// 严格遵循 HTML5 "in cell" 规则：
/// - `</caption>`、`</colgroup>` 在单元格内属于越界闭合，一律忽略；
/// - `</thead>` / `</tbody>` / `</tfoot>` 仅在对应行组打开时终结单元格（直接进入 `<tr>`/`<td>` 时按 HTML5 视为隐式 `tbody`）；
/// - `</td>` 与 `</th>` 仅终结匹配的当前单元格类型（避免 `<td>A</th/>B</td>` 误截断丢字）。
#[derive(Default)]
pub(crate) struct TableCellTracker {
    open_cell: Option<&'static str>,
    open_row_group: Option<&'static str>,
}

impl TableCellTracker {
    pub(crate) fn open_cell(&self) -> Option<&'static str> {
        self.open_cell
    }

    /// 推进一个标签，返回该标签是否终结了此前打开中的单元格。
    pub(crate) fn on_tag(&mut self, tag_name: &str, self_closing: bool) -> bool {
        let was_open = self.open_cell.is_some();
        match tag_name {
            "table" => {
                if self.open_cell.is_none() {
                    self.open_row_group = None;
                }
                false
            }
            "thead" | "tbody" | "tfoot" => {
                self.open_cell = None;
                // HTML5 对非 void 行组标签忽略尾随 `/`（如 `<tfoot/>` 仍开启 tfoot 行组）
                self.open_row_group = Some(match tag_name {
                    "thead" => "thead",
                    "tfoot" => "tfoot",
                    _ => "tbody",
                });
                was_open
            }
            "caption" | "col" | "colgroup" => {
                self.open_cell = None;
                // 按 HTML5 规则进入 caption/col/colgroup 隐式退出当前行组，后续行归属隐式 tbody
                self.open_row_group = None;
                was_open
            }
            "tr" => {
                self.open_cell = None;
                if self.open_row_group.is_none() {
                    self.open_row_group = Some("tbody");
                }
                was_open
            }
            "td" | "th" => {
                if self.open_row_group.is_none() {
                    self.open_row_group = Some("tbody");
                }
                self.open_cell =
                    (!self_closing).then_some(if tag_name == "th" { "th" } else { "td" });
                was_open
            }
            "/td" => {
                if self.open_cell == Some("td") {
                    self.open_cell = None;
                    true
                } else {
                    false
                }
            }
            "/th" => {
                if self.open_cell == Some("th") {
                    self.open_cell = None;
                    true
                } else {
                    false
                }
            }
            "/tr" => {
                self.open_cell = None;
                was_open
            }
            "/thead" | "/tbody" | "/tfoot" => {
                let target = &tag_name[1..];
                if self.open_row_group == Some(target) {
                    self.open_cell = None;
                    self.open_row_group = None;
                    was_open
                } else {
                    false
                }
            }
            "/table" => {
                self.open_cell = None;
                self.open_row_group = None;
                was_open
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagState {
    TagName,
    /// 已遇到尾随 `/` 后仅允许空白与 `>`（兼容 `<br/>` 与可恢复的畸形闭合 `</td/>` / `</td />`）
    ClosingSpace,
    AttrSpace,
    /// `(attr_start)`
    AttrName(usize),
    /// `(attr_start, attr_end)`
    AfterAttrName(usize, usize),
    /// `empty_ok`：是否允许表格缺值容错（`<td rowspan=>`/`<td _=>`/`<td 列名=>`，拦住 `<td data-…=>`/`<td data-···=>`）；
    /// `strong_unquoted`：该属性名若接无引号值（如 `colspan=2`）是否构成强 HTML 属性证据。
    BeforeAttrValue {
        empty_ok: bool,
        strong_unquoted: bool,
    },
    UnquotedValue,
    /// `(quote_char, quote_open_idx)`
    QuotedValue(char, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CustomOpenerKind {
    /// 非暂缓的普通起始标签（按 `keep_unmatched_custom` 区分是否依赖配对存活）
    Ordinary,
    /// 含可疑裸属性但带显式赋值的暂缓起始标签（如 `<ocr-note 注释 x=1>`）：
    /// 让位于无赋值的普通起始标签（`<max-min>`），但优先于自身已可独立保留的外层标签（`<ocr-note class=outer>`）
    ProvisionalAssigned,
    /// 含可疑裸属性且无显式赋值的暂缓起始标签（如 `<ocr-note 注释>` 或 `x<max-min 且 y>0`）：配对优先级最低
    ProvisionalBare,
}

#[derive(Clone, Copy, Debug)]
struct TagMatch {
    close: usize,
    self_closing: bool,
    /// 对含连字符自定义标签：若未在同单元格配对闭合，是否仍应保留为标签（而非退回文本）。
    /// 仅在存在显式赋值且不含未证实可疑裸属性时为 `true`，从而：
    /// - 所有完成引号属性值的标签（可能含内嵌 `<`）必为 `true`，绝不会在降级回文本时暴露内嵌标签；
    /// - 含可疑裸属性且无强属性的自定义起始标签（如 `<ocr-note 注释 x=1>`）仍先进入配对阶段：
    ///   同格有 `</ocr-note>` 则双向确认保留，孤立比较式（如 `x<a-b 且 u=v 且 z>0`）因无引号必不含 `<`，安全退回文本。
    keep_unmatched_custom: bool,
    /// 自定义起始标签的配对优先级分类。
    custom_opener: CustomOpenerKind,
}

/// 判断 `chars[open] == '<'` 是否真正开启一个合法 HTML 标签，返回 `TagMatch`：
/// - `self_closing` 严格由词法状态机确定（只有真正经由语法 `/` 进入 `ClosingSpace` 的非闭合标签才为 `true`，
///   避免把 `<ocr-note data-source=/archive/>`、`<td data-url=https://a/>` 等无引号属性值末尾的 `/` 误判成自闭合）；
/// - 闭合标签同样按 HTML5 词法消费并忽略多余属性（如 `</td title="<td>">`），不让属性值里的字面 `<td>` 泄露成幽灵单元格；
/// - 失败路径自动记忆访问过的 `(AttrName起始下标, mode)`，保证畸形交错引号 HTML 保持严格 O(N) 线性时间；
/// - 注释 `<!-- ... -->` 扫描至配对 `-->`（失败后记录起始偏移，避免 O(N²) 重复扫描）；
/// - 常规标签按 HTML5 属性状态机解析，只在 `attr=` 后的属性值位置进入引号模式，
///   绝不在 OCR 正文比较式 `<td>x<y'</td><td>y'>0</td>` 里的孤立引号处误入引号模式吞掉 `</td><td>` 边界。
fn find_html_tag_end_with_hint(
    chars: &[char],
    open: usize,
    hint: &mut ScanHint,
) -> Option<TagMatch> {
    let mut visited_attr_starts: Vec<(usize, u8)> = Vec::new();
    let res = find_html_tag_end_inner(chars, open, hint, &mut visited_attr_starts);
    if res.is_none() && !visited_attr_starts.is_empty() {
        hint.failed_attr_start.extend(visited_attr_starts);
    }
    res
}

fn find_html_tag_end_inner(
    chars: &[char],
    open: usize,
    hint: &mut ScanHint,
    visited_attr_starts: &mut Vec<(usize, u8)>,
) -> Option<TagMatch> {
    if chars.get(open) != Some(&'<') {
        return None;
    }
    let next = *chars.get(open + 1)?;
    if next == '!' && chars[open..].starts_with(&['<', '!', '-', '-']) {
        let search_from = open + 4;
        if hint
            .no_comment_close_from
            .is_some_and(|from| search_from >= from)
        {
            return None;
        }
        for j in search_from..chars.len().saturating_sub(2) {
            if chars[j] == '-' && chars[j + 1] == '-' && chars[j + 2] == '>' {
                return Some(TagMatch {
                    close: j + 2,
                    self_closing: false,
                    keep_unmatched_custom: false,
                    custom_opener: CustomOpenerKind::Ordinary,
                });
            }
        }
        ScanHint::mark_min(&mut hint.no_comment_close_from, search_from);
        return None;
    }
    if hint.no_gt_from.is_some_and(|from| open + 2 >= from) {
        return None;
    }
    let is_closing = next == '/';
    let name_start = if is_closing {
        if !chars.get(open + 2).is_some_and(char::is_ascii_alphabetic) {
            return None;
        }
        open + 2
    } else if next.is_ascii_alphabetic() {
        open + 1
    } else if next == '!' {
        // 其它声明（如 <!DOCTYPE ...>）：扫描到首个 `>`，遇 `<` 立即放弃
        for (j, &c) in chars.iter().enumerate().skip(open + 2) {
            if c == '>' {
                return Some(TagMatch {
                    close: j,
                    self_closing: false,
                    keep_unmatched_custom: false,
                    custom_opener: CustomOpenerKind::Ordinary,
                });
            }
            if c == '<' {
                return None;
            }
        }
        ScanHint::mark_min(&mut hint.no_gt_from, open + 2);
        return None;
    } else {
        return None;
    };

    // 自该偏移起到 EOF 若未进入引号即到达串尾，说明该偏移之后已无任何 `>`。
    let mut unquoted_scan_from = name_start;
    let mut state = TagState::TagName;
    let mut tag_has_hyphen = false;
    let mut tag_has_custom_only = false;
    let mut is_custom_open = false;
    let mut is_table_tag = false;
    let mut has_attr_value = false;
    // 是否已获得强 HTML 属性证据（至少一个已完成引号属性值，或通过 `is_strong_unquoted_attr_name` 的无引号属性）；
    // 起始标签上出现非标准裸属性（如 `隐藏` 或 `且`）时：
    // - 普通标签须具备强属性证据才放行（保留 `<td 隐藏 title="Use <td> here">` / `<td 隐藏 colspan=2>` / `<td 隐藏 onclick=toggle()>` / `<td 隐藏 data-温度℃=20>`，
    //   拦住 `t<tr 且 u=v 且 z>0` / `t<tr 且 a-b=0>` / `t<tr 且 u=>0`）；
    // - 含连字符自定义起始标签（非自闭合）允许进入同单元格配对阶段由 `</tag>` 确认，未配对时再安全退回文本。
    let mut has_strong_attr = false;
    let mut has_suspect_bare_attr = false;
    // 仅当本次扫描曾在引号属性值内跨过后续 `<` 候选时，后续候选才可能重新踏入本次访问过的 AttrName 起点
    let mut crossed_lt_in_quote = false;
    for (j, &c) in chars.iter().enumerate().skip(name_start) {
        match state {
            TagState::TagName => {
                if is_standard_tag_name_char(c) {
                    if c == '-' {
                        tag_has_hyphen = true;
                    }
                    continue;
                }
                if is_custom_tag_name_char(c) {
                    tag_has_custom_only = true;
                    continue;
                }
                if tag_has_custom_only && !tag_has_hyphen {
                    return None;
                }
                if c == '>' {
                    return Some(TagMatch {
                        close: j,
                        self_closing: false,
                        keep_unmatched_custom: false,
                        custom_opener: CustomOpenerKind::Ordinary,
                    });
                }
                if c == '/' {
                    is_custom_open = tag_has_hyphen && !is_closing;
                    state = TagState::ClosingSpace;
                    continue;
                }
                if is_html_whitespace(c) {
                    // 按 HTML5 词法，起始标签与闭合标签统一进入 AttrSpace（消费并忽略闭合标签残留属性如 `</td 隐藏 title="<td>">`）
                    is_custom_open = tag_has_hyphen && !is_closing;
                    is_table_tag = is_table_structure_tag(&chars[name_start..j]);
                    state = TagState::AttrSpace;
                    continue;
                }
                // 标签名后紧跟 `'`、`"`、`<` 或其它非法字符（如 `x<y'`）→ 非 HTML 标签
                return None;
            }
            TagState::ClosingSpace => {
                if c == '>' {
                    // 显式语法 `/` 接 `>` 对自定义起始标签（如 `<ocr-note 注释 x=1 />`）本身即为强自闭合证据
                    let valid = !has_suspect_bare_attr || has_strong_attr || is_custom_open;
                    return valid.then_some(TagMatch {
                        close: j,
                        self_closing: !is_closing,
                        keep_unmatched_custom: has_attr_value && valid,
                        custom_opener: CustomOpenerKind::Ordinary,
                    });
                }
                if is_html_whitespace(c) {
                    continue;
                }
                return None;
            }
            TagState::AttrSpace => {
                if c == '>' {
                    let strong_or_clean = !has_suspect_bare_attr || has_strong_attr;
                    return (strong_or_clean || is_custom_open).then_some(TagMatch {
                        close: j,
                        self_closing: false,
                        keep_unmatched_custom: has_attr_value && strong_or_clean,
                        custom_opener: if strong_or_clean {
                            CustomOpenerKind::Ordinary
                        } else if has_attr_value {
                            CustomOpenerKind::ProvisionalAssigned
                        } else {
                            CustomOpenerKind::ProvisionalBare
                        },
                    });
                }
                if is_html_whitespace(c) {
                    continue;
                }
                if c == '/' {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if is_html_attr_name_char(c) {
                    let mode = encode_attr_memo_mode(
                        is_custom_open,
                        is_closing,
                        is_table_tag,
                        has_strong_attr,
                        has_suspect_bare_attr,
                    );
                    if hint.failed_attr_start.contains(&(j, mode)) {
                        return None;
                    }
                    if crossed_lt_in_quote {
                        visited_attr_starts.push((j, mode));
                    }
                    state = TagState::AttrName(j);
                    continue;
                }
                return None;
            }
            TagState::AttrName(attr_start) => {
                if is_html_attr_name_char(c) {
                    continue;
                }
                let attr = &chars[attr_start..j];
                if c == '=' {
                    let empty_ok = if is_closing {
                        if has_data_prefix(attr) {
                            is_valid_assigned_data_attr(attr)
                        } else {
                            is_valid_closing_attr(attr)
                        }
                    } else {
                        is_valid_empty_assigned_attr(attr)
                    };
                    state = TagState::BeforeAttrValue {
                        empty_ok,
                        strong_unquoted: is_strong_unquoted_attr_name(attr),
                    };
                    continue;
                }
                if is_html_whitespace(c) {
                    state = TagState::AfterAttrName(attr_start, j);
                    continue;
                }
                if c == '>' || c == '/' {
                    if is_closing {
                        if !is_valid_closing_attr(attr) {
                            return None;
                        }
                    } else if !is_valid_bare_attr(attr) {
                        if !is_deferrable_open_bare_attr(attr) {
                            return None;
                        }
                        has_suspect_bare_attr = true;
                    }
                    if c == '>' {
                        let strong_or_clean = !has_suspect_bare_attr || has_strong_attr;
                        return (strong_or_clean || is_custom_open).then_some(TagMatch {
                            close: j,
                            self_closing: false,
                            keep_unmatched_custom: has_attr_value && strong_or_clean,
                            custom_opener: if strong_or_clean {
                                CustomOpenerKind::Ordinary
                            } else if has_attr_value {
                                CustomOpenerKind::ProvisionalAssigned
                            } else {
                                CustomOpenerKind::ProvisionalBare
                            },
                        });
                    }
                    state = TagState::ClosingSpace;
                    continue;
                }
                return None;
            }
            TagState::AfterAttrName(attr_start, attr_end) => {
                let attr = &chars[attr_start..attr_end];
                if c == '=' {
                    let empty_ok = if is_closing {
                        if has_data_prefix(attr) {
                            is_valid_assigned_data_attr(attr)
                        } else {
                            is_valid_closing_attr(attr)
                        }
                    } else {
                        is_valid_empty_assigned_attr(attr)
                    };
                    state = TagState::BeforeAttrValue {
                        empty_ok,
                        strong_unquoted: is_strong_unquoted_attr_name(attr),
                    };
                    continue;
                }
                if is_html_whitespace(c) {
                    continue;
                }
                if is_closing {
                    if !is_valid_closing_attr(attr) {
                        return None;
                    }
                } else if !is_valid_bare_attr(attr) {
                    if !is_deferrable_open_bare_attr(attr) {
                        return None;
                    }
                    has_suspect_bare_attr = true;
                }
                if c == '>' {
                    let strong_or_clean = !has_suspect_bare_attr || has_strong_attr;
                    return (strong_or_clean || is_custom_open).then_some(TagMatch {
                        close: j,
                        self_closing: false,
                        keep_unmatched_custom: has_attr_value && strong_or_clean,
                        custom_opener: if strong_or_clean {
                            CustomOpenerKind::Ordinary
                        } else if has_attr_value {
                            CustomOpenerKind::ProvisionalAssigned
                        } else {
                            CustomOpenerKind::ProvisionalBare
                        },
                    });
                }
                if c == '/' {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if is_html_attr_name_char(c) {
                    let mode = encode_attr_memo_mode(
                        is_custom_open,
                        is_closing,
                        is_table_tag,
                        has_strong_attr,
                        has_suspect_bare_attr,
                    );
                    if hint.failed_attr_start.contains(&(j, mode)) {
                        return None;
                    }
                    if crossed_lt_in_quote {
                        visited_attr_starts.push((j, mode));
                    }
                    state = TagState::AttrName(j);
                    continue;
                }
                return None;
            }
            TagState::BeforeAttrValue {
                empty_ok,
                strong_unquoted,
            } => {
                if is_html_whitespace(c) {
                    continue;
                }
                if c == '"' {
                    if hint.no_double_quote_from.is_some_and(|from| j + 1 >= from) {
                        return None;
                    }
                    has_attr_value = true;
                    state = TagState::QuotedValue('"', j);
                    continue;
                }
                if c == '\'' {
                    if hint.no_single_quote_from.is_some_and(|from| j + 1 >= from) {
                        return None;
                    }
                    has_attr_value = true;
                    state = TagState::QuotedValue('\'', j);
                    continue;
                }
                if c == '<' {
                    return None;
                }
                if c == '>' {
                    // 容错畸形表格标签缺失属性值（如 `<td rowspan=>`、`<td _=>`、`<td data-_=>`、`<td 列名=>`、`<td 隐藏 rowspan=>`），避免丢掉单元格边界；
                    // 若前面存在可疑裸属性，则要求已有强属性证据或当前缺值属性本身属于强 HTML 属性（放行 `<td 隐藏 rowspan=>`，拦住 `t<tr 且 u=>0`）。
                    return (is_table_tag
                        && empty_ok
                        && (!has_suspect_bare_attr || has_strong_attr || strong_unquoted))
                        .then_some(TagMatch {
                            close: j,
                            self_closing: false,
                            keep_unmatched_custom: false,
                            custom_opener: CustomOpenerKind::Ordinary,
                        });
                }
                has_attr_value = true;
                if strong_unquoted {
                    has_strong_attr = true;
                }
                state = TagState::UnquotedValue;
            }
            TagState::UnquotedValue => {
                if c == '>' {
                    let strong_or_clean = !has_suspect_bare_attr || has_strong_attr;
                    return (strong_or_clean || is_custom_open).then_some(TagMatch {
                        close: j,
                        self_closing: false,
                        keep_unmatched_custom: has_attr_value && strong_or_clean,
                        custom_opener: if strong_or_clean {
                            CustomOpenerKind::Ordinary
                        } else if has_attr_value {
                            CustomOpenerKind::ProvisionalAssigned
                        } else {
                            CustomOpenerKind::ProvisionalBare
                        },
                    });
                }
                if is_html_whitespace(c) {
                    state = TagState::AttrSpace;
                    continue;
                }
                // 按 HTML5 无引号属性值规则，字面引号（如 `style=font-family:'Arial'`、`@click=select('x')`）属于值内容，仅遇 `<` 放弃
                if c == '<' {
                    return None;
                }
            }
            TagState::QuotedValue(q, _) => {
                if c == q {
                    has_strong_attr = true;
                    state = TagState::AttrSpace;
                    unquoted_scan_from = j + 1;
                } else if c == '<' {
                    crossed_lt_in_quote = true;
                }
            }
        }
    }
    match state {
        TagState::QuotedValue('"', q_open) => {
            ScanHint::mark_min(&mut hint.no_double_quote_from, q_open + 1);
        }
        TagState::QuotedValue('\'', q_open) => {
            ScanHint::mark_min(&mut hint.no_single_quote_from, q_open + 1);
        }
        _ => {
            ScanHint::mark_min(&mut hint.no_gt_from, unquoted_scan_from);
        }
    }
    None
}

fn parse_tag_name(chars: &[char], open: usize, close: usize) -> String {
    let inner = &chars[open + 1..close];
    let mut name = String::new();
    let mut iter = inner
        .iter()
        .skip_while(|c| is_html_whitespace(**c))
        .peekable();
    if iter.peek() == Some(&&'/') {
        name.push('/');
        iter.next();
    }
    for &c in iter {
        if is_tag_name_char(c) {
            name.push(c.to_ascii_lowercase());
        } else {
            break;
        }
    }
    name
}

fn is_custom_element_tag_name(name: &str) -> bool {
    let base = name.strip_prefix('/').unwrap_or(name);
    base.contains('-')
}

/// 找出应退回文本的未配对含连字符自定义标签：
/// - 合法配对或自闭合自定义元素（`<ocr-note_v2>…</ocr-note_v2>`、`<ocr-note data-source=/archive/>…</ocr-note>`、`<ocr-note_v2/>`）
///   及带显式 `attr=val` 的自定义起始标签（按 HTML5 规范保持其属性值不被拆成幽灵单元格，如 `<ocr-note title="Use <td> here">`）均保留为标签；
/// - 仅对无显式赋值（`has_attr_value == false`，按词法保证内部绝不含 `<`/引号）且未配对闭合的孤立形态（如 `x<y_1-2>0`、`x<y-2>0` 或孤立闭合 `</y_1-2>`）
///   在单遍扫描内原位退回文本并合并相邻文本片段，确保严格 O(N) 线性时间且绝不误拆引号属性。
fn find_unmatched_custom_tag_indices(
    tokens: &[HtmlToken],
    token_keep_unmatched_custom: &[bool],
    token_custom_opener: &[CustomOpenerKind],
) -> Vec<usize> {
    if !tokens.iter().any(|t| {
        matches!(
            t,
            HtmlToken::Tag {
                name,
                self_closing: false,
                ..
            } if is_custom_element_tag_name(name)
        )
    }) {
        return Vec::new();
    }
    #[derive(Default)]
    struct OpenerStacks {
        /// 普通且无显式赋值的起始标签（依赖配对才能保留，如 `<max-min>`）
        ordinary_unretained: Vec<usize>,
        /// 含可疑裸属性但带显式赋值的暂缓起始标签（如 `<ocr-note 注释 x=1>`）
        provisional_assigned: Vec<usize>,
        /// 带强显式赋值的普通起始标签（即使未配对也能保留，如 `<ocr-note class=outer>`）
        ordinary_retained: Vec<usize>,
        /// 含可疑裸属性且无显式赋值的暂缓起始标签（如 `<ocr-note 注释>` 或 `x<max-min 且 y>0`）
        provisional_bare: Vec<usize>,
    }
    let mut cell_epoch: usize = 0;
    let mut tracker = TableCellTracker::default();
    let mut scope: Option<usize> = None;
    // 闭合标签按四级优先级配对：
    // 1) ordinary_unretained（保住真实 `<max-min>` 不被 `x<max-min 且 y>0` 抢占）
    // 2) provisional_assigned（当外层 `<ocr-note class=outer>` 本身独立保留时，允许内层 `<ocr-note 注释 x=1>` 拿到闭合标签）
    // 3) ordinary_retained（优先于无赋值比较式 `x<ocr-note 且 y>0`）
    // 4) provisional_bare（孤立可疑裸属性配对，如 `<ocr-note 注释>…</ocr-note>`）
    let mut stacks: HashMap<(&str, Option<usize>), OpenerStacks> = HashMap::new();
    let mut matched = vec![false; tokens.len()];

    for (idx, tok) in tokens.iter().enumerate() {
        let HtmlToken::Tag {
            name, self_closing, ..
        } = tok
        else {
            continue;
        };
        let is_cell_start = matches!(name.as_str(), "td" | "th");
        let closed_prev = tracker.on_tag(name.as_str(), *self_closing);
        if is_cell_start {
            if tracker.open_cell().is_some() {
                cell_epoch += 1;
                scope = Some(cell_epoch);
            } else {
                scope = None;
            }
            continue;
        }
        if closed_prev {
            scope = None;
            continue;
        }
        if !is_custom_element_tag_name(name) {
            continue;
        }
        if *self_closing {
            matched[idx] = true;
            continue;
        }
        if let Some(base) = name.strip_prefix('/') {
            if let Some(open_idx) = stacks.get_mut(&(base, scope)).and_then(|s| {
                s.ordinary_unretained
                    .pop()
                    .or_else(|| s.provisional_assigned.pop())
                    .or_else(|| s.ordinary_retained.pop())
                    .or_else(|| s.provisional_bare.pop())
            }) {
                matched[open_idx] = true;
                matched[idx] = true;
            }
        } else {
            let entry = stacks.entry((name.as_str(), scope)).or_default();
            match token_custom_opener[idx] {
                CustomOpenerKind::Ordinary if token_keep_unmatched_custom[idx] => {
                    entry.ordinary_retained.push(idx);
                }
                CustomOpenerKind::Ordinary => entry.ordinary_unretained.push(idx),
                CustomOpenerKind::ProvisionalAssigned => entry.provisional_assigned.push(idx),
                CustomOpenerKind::ProvisionalBare => entry.provisional_bare.push(idx),
            }
        }
    }

    tokens
        .iter()
        .enumerate()
        .filter_map(|(idx, tok)| match tok {
            HtmlToken::Tag { name, .. } if is_custom_element_tag_name(name) && !matched[idx] => {
                // 带显式 `attr=val` 且非暂缓判定的未配对自定义标签（含起始与闭合，如 `</ocr-note title="<span data-code='CE0'>">`）
                // 保持为标签，不把属性值内嵌标记暴露给 OCR 混淆检测；其余孤立形态退回文本。
                (!token_keep_unmatched_custom[idx]).then_some(idx)
            }
            _ => None,
        })
        .collect()
}

fn downgrade_tokens_to_text(tokens: Vec<HtmlToken>, unmatched: &[usize]) -> Vec<HtmlToken> {
    let mut is_unmatched = vec![false; tokens.len()];
    for &idx in unmatched {
        is_unmatched[idx] = true;
    }
    let mut out: Vec<HtmlToken> = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.into_iter().enumerate() {
        let tok = if is_unmatched[idx] {
            match tok {
                HtmlToken::Tag { open, close, .. } => HtmlToken::Text {
                    start: open,
                    end: close + 1,
                },
                other => other,
            }
        } else {
            tok
        };
        if let (Some(HtmlToken::Text { end: prev_end, .. }), HtmlToken::Text { start, end }) =
            (out.last_mut(), &tok)
            && *prev_end == *start
        {
            *prev_end = *end;
            continue;
        }
        out.push(tok);
    }
    out
}

/// 将表格 HTML 的字符切片切分为 `Tag` 与 `Text` token 序列（不 panic，畸形 HTML 容错且单遍线性时间）。
pub(crate) fn scan_html_tokens(chars: &[char]) -> Vec<HtmlToken> {
    let mut tokens = Vec::new();
    let mut token_keep_unmatched_custom = Vec::new();
    let mut token_custom_opener = Vec::new();
    let mut i = 0usize;
    let mut text_start: Option<usize> = None;
    let mut hint = ScanHint::default();

    while i < chars.len() {
        if chars[i] == '<'
            && let Some(matched) = find_html_tag_end_with_hint(chars, i, &mut hint)
        {
            if let Some(start) = text_start.take() {
                tokens.push(HtmlToken::Text { start, end: i });
                token_keep_unmatched_custom.push(false);
                token_custom_opener.push(CustomOpenerKind::Ordinary);
            }
            let name = parse_tag_name(chars, i, matched.close);
            tokens.push(HtmlToken::Tag {
                open: i,
                close: matched.close,
                name,
                self_closing: matched.self_closing,
            });
            token_keep_unmatched_custom.push(matched.keep_unmatched_custom);
            token_custom_opener.push(matched.custom_opener);
            i = matched.close + 1;
            continue;
        }
        if text_start.is_none() {
            text_start = Some(i);
        }
        i += 1;
    }
    if let Some(start) = text_start {
        tokens.push(HtmlToken::Text {
            start,
            end: chars.len(),
        });
        token_keep_unmatched_custom.push(false);
        token_custom_opener.push(CustomOpenerKind::Ordinary);
    }
    let unmatched = find_unmatched_custom_tag_indices(
        &tokens,
        &token_keep_unmatched_custom,
        &token_custom_opener,
    );
    if unmatched.is_empty() {
        tokens
    } else {
        downgrade_tokens_to_text(tokens, &unmatched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thead_never_matches_td_th_regexes() {
        let html = "<table><thead><tr><th>列A</th><th>列B</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>";
        let rows: Vec<&str> = TR_ROW.find_iter(html).map(|m| m.as_str()).collect();
        assert_eq!(rows.len(), 2);
        // 整段 html 里只有 2 个 <th> + 2 个 <td>，<thead> 不得被计入
        assert_eq!(TD_TH_OPEN.find_iter(html).count(), 4);
        let cells: Vec<&str> = TD_TH_CELL
            .captures_iter(html)
            .map(|c| c.get(2).unwrap().as_str())
            .collect();
        assert_eq!(cells, vec!["列A", "列B", "1", "2"]);
    }

    #[test]
    fn scan_html_tokens_preserves_unescaped_less_than() {
        let samples = [
            "<table><tr><td>误差 < 5%</td><td>正常</td></tr></table>",
            "<table><tr><td>a<5 且 b>3</td></tr></table>",
            "<table><tr><td>x<y</td></tr></table>",
        ];
        for sample in samples {
            let chars: Vec<char> = sample.chars().collect();
            let tokens = scan_html_tokens(&chars);
            let texts: Vec<String> = tokens
                .iter()
                .filter_map(|t| match t {
                    HtmlToken::Text { start, end } => Some(chars[*start..*end].iter().collect()),
                    _ => None,
                })
                .collect();
            assert!(!texts.is_empty(), "应保留单元格文本: {sample}");
            assert!(
                texts[0].contains('<'),
                "未转义 `<` 不应被误吞为标签: {sample} -> {texts:?}"
            );
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/td")),
                "`</td>` 必须被正常识别: {sample}"
            );
        }
    }

    #[test]
    fn scan_html_tokens_respects_quoted_attributes_and_comments() {
        let html = r#"<table><tr><td title="p < 0.05" data-expr='a > b'>显著</td><!-- don't break --><td>对照</td></tr></table>"#;
        let chars: Vec<char> = html.chars().collect();
        let tokens = scan_html_tokens(&chars);
        let td_opens = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        assert_eq!(td_opens, 2, "带引号 `<`/`>` 属性的 `<td>` 必须正常识别");
        let texts: Vec<String> = tokens
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(chars[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["显著", "对照"]);
    }

    #[test]
    fn scan_html_tokens_keeps_cell_boundary_on_unescaped_comparison_with_quotes() {
        // 回归：连续两个 OCR 单元格含 `x<y'` 与 `y'>0` 时，绝不能把 `<y'</td><td>y'>` 误吞成单个标签
        let html = "<table><tr><td>x<y'</td><td>y'>0</td></tr></table>";
        let chars: Vec<char> = html.chars().collect();
        let tokens = scan_html_tokens(&chars);
        let texts: Vec<String> = tokens
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(chars[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["x<y'", "y'>0"]);
        let td_closes = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/td"))
            .count();
        assert_eq!(td_closes, 2);
    }

    #[test]
    fn scan_html_tokens_handles_many_unclosed_comments_in_linear_time() {
        let mut html = String::from("<table><tr><td>");
        for _ in 0..5000 {
            html.push_str("<!--");
        }
        html.push_str("</td></tr></table>");
        let chars: Vec<char> = html.chars().collect();
        let tokens = scan_html_tokens(&chars);
        assert!(
            tokens
                .iter()
                .any(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/td"))
        );
    }

    #[test]
    fn scan_html_tokens_scopes_hints_and_accepts_non_ascii_attr_names() {
        // 回归 1：畸形未闭合 `<a title="...` 吞过 `>` 后在末尾闭合引号到达 EOF，绝不能屏蔽中间原本合法的 `</td><td>y</td>`
        let html = r#"<table><tr><td>x<a title="</td><td>y</td>""#;
        let chars: Vec<char> = html.chars().collect();
        let tokens = scan_html_tokens(&chars);
        let td_opens = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        let td_closes = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/td"))
            .count();
        assert_eq!(
            td_opens, 2,
            "后续合法 <td> 不得被前置畸形标签的 hint 误屏蔽"
        );
        assert_eq!(
            td_closes, 2,
            "后续合法 </td> 不得被前置畸形标签的 hint 误屏蔽"
        );

        // 回归 2：任意 HTML 标签的显式赋值 Unicode 属性（如 `<td data-列="1">`、`<time data-日期="2026-12-02">`）必须被识别为标签
        let non_ascii = r#"<table><tr><td data-列="1"><time data-日期="2026-12-02">12月2日</time></td><td>乙</td></tr></table>"#;
        let chars2: Vec<char> = non_ascii.chars().collect();
        let tokens2 = scan_html_tokens(&chars2);
        let td_opens2 = tokens2
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        assert_eq!(td_opens2, 2);
        let texts2: Vec<String> = tokens2
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(chars2[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(texts2, vec!["12月2日", "乙"]);

        // 回归 3：OCR 正文里的比较式与占位符（`x<y 且 y>0`、`x<y + 1>0`、`t<tr 且 t>0`、`t<tr + 1>0`、`Use <td data-…> for metadata`、`Use <td data-列名︙> for metadata`）均不得被误吞成标签；
        // 合法 `data-*` 空值 Unicode 属性（含天城文元音附标 `<td data-नाम>`、NFD 组合符与中点 `<td data-項目・番号>`）及自定义元素 `<td-note>` 必须正确识别
        let cmp_html = "<table><tr><td data-列>x<y 且 y>0</td><td>x<y + 1>0</td><td>t<tr 且 t>0</td><td>t<tr + 1>0</td><td>Use <td data-…> for metadata</td><td>Use <td data-列名︙> for metadata</td><td data-नाम>First</td><td data-項目・番号>JP</td><td><span data-cafe\u{0301}>NFD</span></td><td><td-note data-列=\"1\">甲</td-note></td></tr></table>";
        let chars3: Vec<char> = cmp_html.chars().collect();
        let tokens3 = scan_html_tokens(&chars3);
        let tr_opens3 = tokens3
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "tr"))
            .count();
        assert_eq!(tr_opens3, 1, "比较式 `t<tr 且 t>0` 不得误判为新行 <tr>");
        let td_opens3 = tokens3
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        assert_eq!(
            td_opens3, 10,
            "应恰有 10 个 td，占位符 `<td data-…>`/`<td data-列名︙>` 与自定义 `<td-note>` 均不得误计为 td"
        );
        assert!(
            tokens3
                .iter()
                .any(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td-note"))
        );
        let texts3: Vec<String> = tokens3
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(chars3[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts3,
            vec![
                "x<y 且 y>0",
                "x<y + 1>0",
                "t<tr 且 t>0",
                "t<tr + 1>0",
                "Use <td data-…> for metadata",
                "Use <td data-列名︙> for metadata",
                "First",
                "JP",
                "NFD",
                "甲",
            ]
        );
    }

    #[test]
    fn scan_html_tokens_handles_html_whitespace_custom_elements_and_empty_table_attr() {
        // 1) 无引号属性值内含 NBSP（\u{00A0}）按 HTML5 属于值本身，不得被拆成非法裸属性
        // 2) 成对/自闭合的合法 HTML5 自定义元素（含 `-` 与 `_`/`.`/Unicode/ZWNJ，如 `ocr-note_v2`、`ocr-note.v2`、`ocr-注`、`ocr-می‌رود`）须识别为标签；
        //    无连字符比较式（`x<y_1>0`、`x<y.z>0`）、含减号未成对比较式（`x<y_1-2>0`、`x<y-2>0`）与含中文逗号的 `x<a-b，c>0` 仍保留为文本
        // 3) 合法属性名（含普通 Unicode 属性名 `<td 列名=>`）缺失值的畸形表格标签保留单元格边界；
        //    占位符缺值形态（`Use <td data-…=> for metadata`）仍拦住不建幽灵单元格
        // 4) 无引号属性值以 `/` 结尾（`<ocr-note data-source=/archive/>正文</ocr-note>`、`<td data-url=https://a/>`）不得误判成自闭合；
        //    未闭合但带显式属性的 `<ocr-note title="Use <td> here">甲</td>` 不得把引号内 `<td>` 重扫成幽灵单元格
        let html = "<table><tr>\
            <td title=费率\u{00A0}5%>甲</td>\
            <td><ocr-note_v2 class=\"a\">注1</ocr-note_v2><ocr-note.v2>注2</ocr-note.v2><ocr-注>注3</ocr-注><ocr-می\u{200C}رود>波斯</ocr-می\u{200C}رود><ocr-note data-source=/archive/>归档</ocr-note></td>\
            <td rowspan=>缺值单元格</td>\
            <td _=>下划线属性缺值</td>\
            <td 列名=>中文属性缺值</td>\
            <th colspan= >缺值表头</th>\
            <td data-url=https://a/>链接单元格</td>\
            <td><ocr-note title=\"Use <td> here\">未闭合属性标签</td>\
            <td>Use <td data-…=> for metadata</td>\
            <td>Use <td data-···=> for metadata</td>\
            <td>x<y_1>0</td>\
            <td>x<y.z>0</td>\
            <td>x<y_1-2>0</td>\
            <td>x<y-2>0</td>\
            <td>x<a-b，c>0</td>\
            </tr></table>";
        let chars: Vec<char> = html.chars().collect();
        let tokens = scan_html_tokens(&chars);

        let td_opens = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        let th_opens = tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "th"))
            .count();
        assert_eq!(td_opens, 14);
        assert_eq!(th_opens, 1);

        for expected_tag in [
            "ocr-note_v2",
            "/ocr-note_v2",
            "ocr-note.v2",
            "/ocr-note.v2",
            "ocr-注",
            "/ocr-注",
            "ocr-می\u{200C}رود",
            "/ocr-می\u{200C}رود",
            "ocr-note",
            "/ocr-note",
        ] {
            assert!(
                tokens
                    .iter()
                    .any(|t| matches!(t, HtmlToken::Tag { name, .. } if name == expected_tag)),
                "应识别自定义元素标签 {expected_tag}"
            );
        }

        let texts: Vec<String> = tokens
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(chars[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                "甲",
                "注1",
                "注2",
                "注3",
                "波斯",
                "归档",
                "缺值单元格",
                "下划线属性缺值",
                "中文属性缺值",
                "缺值表头",
                "链接单元格",
                "未闭合属性标签",
                "Use <td data-…=> for metadata",
                "Use <td data-···=> for metadata",
                "x<y_1>0",
                "x<y.z>0",
                "x<y_1-2>0",
                "x<y-2>0",
                "x<a-b，c>0",
            ]
        );

        // 5) 多属性分别带引号内的 `</td>` 与 `<td>`（如 `title="Close with </td>" data-example="<td>"`）
        //    按 HTML5 规范属于引号属性值，绝不得被拆成幽灵单元格；
        //    同时兼容畸形尾斜杠闭合 `</td/>` / `</td />`、含残留属性的闭合标签 `</td title="<td>">`、
        //    含 ZWNJ 的 `data-می‌رود` 裸属性、HTML5 无引号属性值字面引号，
        //    以及不匹配闭合 `</th/>` 不打断同格内 `<ocr-note>…</ocr-note>` 配对作用域
        let extra = "<table><caption>Heading<td --label=O'Reilly>隐式退出标题</td>\
            <td><ocr-note title=\"Close with </td>\" data-example=\"<td>\">完整属性文本</td/>\
            <td data-می\u{200C}رود>波斯数据属性</td />\
            <td 隐藏 title=\"Use <td> here\">裸属性加引号属性</td>\
            <td 隐藏 colspan=2>裸属性加无引号合并列</td>\
            <td 隐藏 inputmode=numeric>42</td>\
            <td 隐藏 onclick=toggle()>事件格</td>\
            <td 隐藏 v-on:click.stop=toggle>指令格</td>\
            <td 隐藏 rowspan=>裸属性加缺值合并行</td>\
            <td data-_=>下划线数据缺值</td>\
            <td 隐藏 data-col1=2>裸属性加数据列</td>\
            <td 隐藏 data-温度℃=20>温度数据格</td>\
            <td 隐藏 列名=温度>中文属性格</td>\
            <td><ocr-note 注释 code=CE0>配对注释格</ocr-note>与<ocr-note 注释 x=1>弱属性配对</ocr-note>与<ocr-note 注释 x=1 />自闭合后</td>\
            <td><ocr-note class=outer><ocr-note 注释 x=1>嵌套外层未闭</ocr-note></td>\
            <td><max-min>x<max-min 且 y>0</max-min></td>\
            <td>t<tr 且 u=v 且 z>0 与 t<tr 且 a-b=0 且 a-=1 与 t<tr 且 u=>0 与 x<a-b 且 u=v 且 z>0</td>\
            <td>A</td 隐藏 title=\"<td>\"><td>B</td -label title=\"<td>\">\
            <td>R</td data-range-1..5 title=\"<td>\"><td>S</td ±>\
            <td>Use </td data-…>, </td data-…=>, </td data-..>, </td ...> and </td ···> literally</td>\
            <td>P</ocr-note title=\"<span data-code='CE0'>\">Q</td>\
            <td style=font-family:'Arial'>字面引号值</td>\
            <td>C<td -label=O'Reilly's>省略闭合格</td>\
            <td data-label:=O'Reilly>带冒号无引号值</td>\
            <td><span @click=select('x') title=\"Use <td> here\">框架事件</span></td>\
            <td><span -label=O'Reilly title=\"Use <td> here\">行内短横属性</span></td>\
            <td><ocr-note title=\"source\">A</th/>B</ocr-note></td>\
            </tr></table>";
        let ex_chars: Vec<char> = extra.chars().collect();
        let ex_tokens = scan_html_tokens(&ex_chars);
        let ex_td_opens = ex_tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "td"))
            .count();
        let ex_td_closes = ex_tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/td"))
            .count();
        assert_eq!(
            ex_td_opens, 30,
            "应恰有 30 个 td（含 `<td 隐藏 列名=温度>`、`<td 隐藏 v-on:click.stop=toggle>`、`<td data-_=>`、嵌套 `<ocr-note class=outer><ocr-note 注释 x=1>` 与 `<max-min>` 不被抢占）"
        );
        assert_eq!(
            ex_td_closes, 29,
            "闭合标签占位符 `</td data-…>` / `</td data-…=>` / `</td ...>` 不得误判为 /td（其中 1 格省略闭合）"
        );
        let ex_tr_opens = ex_tokens
            .iter()
            .filter(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "tr"))
            .count();
        assert_eq!(
            ex_tr_opens, 0,
            "含可疑裸属性的无引号比较式 `t<tr 且 u=v 且 z>0` / `t<tr 且 u=>0` 不得误判为 <tr>"
        );
        assert!(
            ex_tokens
                .iter()
                .any(|t| matches!(t, HtmlToken::Tag { name, .. } if name == "/ocr-note")),
            "单元格内不匹配 `</th/>` 不得打断 `<ocr-note>…</ocr-note>` 配对"
        );
        let ex_texts: Vec<String> = ex_tokens
            .iter()
            .filter_map(|t| match t {
                HtmlToken::Text { start, end } => Some(ex_chars[*start..*end].iter().collect()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ex_texts,
            vec![
                "Heading",
                "隐式退出标题",
                "完整属性文本",
                "波斯数据属性",
                "裸属性加引号属性",
                "裸属性加无引号合并列",
                "42",
                "事件格",
                "指令格",
                "裸属性加缺值合并行",
                "下划线数据缺值",
                "裸属性加数据列",
                "温度数据格",
                "中文属性格",
                "配对注释格",
                "与",
                "弱属性配对",
                "与",
                "自闭合后",
                "嵌套外层未闭",
                "x<max-min 且 y>0",
                "t<tr 且 u=v 且 z>0 与 t<tr 且 a-b=0 且 a-=1 与 t<tr 且 u=>0 与 x<a-b 且 u=v 且 z>0",
                "A",
                "B",
                "R",
                "S",
                "Use </td data-…>, </td data-…=>, </td data-..>, </td ...> and </td ···> literally",
                "P",
                "Q",
                "字面引号值",
                "C",
                "省略闭合格",
                "带冒号无引号值",
                "框架事件",
                "行内短横属性",
                "A",
                "B",
            ]
        );

        // 6) 重复交错引号畸形标签 `<td a=' " x=n' b=" ` × 5000 须借 failed_attr_start 记忆化在线性时间内完成；
        //    而无引号跨 `<` 的简单重复畸形片段 `<td x ` × 5000 不得写入 failed_attr_start（零额外哈希内存）
        let malformed = "<td a=' \" x=n' b=\" ".repeat(5000);
        let m_chars: Vec<char> = malformed.chars().collect();
        let m_tokens = scan_html_tokens(&m_chars);
        assert_eq!(m_tokens.len(), 1);
        assert!(matches!(m_tokens[0], HtmlToken::Text { .. }));

        let simple_malformed = "<td x ".repeat(5000);
        let sm_chars: Vec<char> = simple_malformed.chars().collect();
        let mut sm_hint = ScanHint::default();
        for idx in (0..sm_chars.len()).step_by(6) {
            assert!(find_html_tag_end_with_hint(&sm_chars, idx, &mut sm_hint).is_none());
        }
        assert!(
            sm_hint.failed_attr_start.is_empty(),
            "未在引号内跨 `<` 的简单失败片段不得向 failed_attr_start 累积内存"
        );
    }
}
