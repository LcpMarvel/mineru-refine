// 共享 HTML 表格词法/正则件与通用文本辅助函数。
// 统一 garbled / confusion / mechanical / detect / invariant / ops / agent_loop 的底层定义，
// 避免多份副本各自漂移（如 `(?i)<t[dh]` 误匹配 `<thead>`、盲扫 `<` 吞掉 `误差 < 5%`）。

use regex::Regex;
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

/// 扫描提示：记录已知无法闭合的边界，保证畸形 HTML（如海量未闭合 `<!--` 或 `<a`）仍保持 O(N) 线性时间。
#[derive(Default)]
struct ScanHint {
    no_comment_close: bool,
    no_tag_close: bool,
    no_double_quote: bool,
    no_single_quote: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagState {
    TagName,
    ClosingSpace,
    AttrSpace,
    AttrName,
    AfterAttrName,
    BeforeAttrValue,
    UnquotedValue,
    QuotedValue(char),
}

/// 判断 `chars[open] == '<'` 是否真正开启一个合法 HTML 标签并返回闭合 `>` 的字符下标。
/// - 注释 `<!-- ... -->` 扫描至配对 `-->`（失败后通过 `hint` 记忆，避免 O(N²) 重复扫描）；
/// - 常规标签按 HTML 属性状态机解析：只在 `attr=` 后的属性值位置进入引号模式
///   （兼容 `<td title="p < 0.05">`、`<td title="a > b">`），绝不在 OCR 正文比较式
///   `<td>x<y'</td><td>y'>0</td>` 里的孤立引号处误入引号模式吞掉 `</td><td>` 边界。
fn find_html_tag_end_with_hint(chars: &[char], open: usize, hint: &mut ScanHint) -> Option<usize> {
    if chars.get(open) != Some(&'<') {
        return None;
    }
    let next = *chars.get(open + 1)?;
    if next == '!' && chars[open..].starts_with(&['<', '!', '-', '-']) {
        if hint.no_comment_close {
            return None;
        }
        for j in (open + 4)..chars.len().saturating_sub(2) {
            if chars[j] == '-' && chars[j + 1] == '-' && chars[j + 2] == '>' {
                return Some(j + 2);
            }
        }
        hint.no_comment_close = true;
        return None;
    }
    if hint.no_tag_close {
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
                return Some(j);
            }
            if c == '<' {
                return None;
            }
        }
        hint.no_tag_close = true;
        return None;
    } else {
        return None;
    };

    let mut state = TagState::TagName;
    for (j, &c) in chars.iter().enumerate().skip(name_start) {
        match state {
            TagState::TagName => {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | ':') {
                    continue;
                }
                if c == '>' {
                    return Some(j);
                }
                if c == '/' && !is_closing {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if c.is_whitespace() {
                    state = if is_closing {
                        TagState::ClosingSpace
                    } else {
                        TagState::AttrSpace
                    };
                    continue;
                }
                // 标签名后紧跟 `'`、`"`、`<` 或其它非法字符（如 `x<y'`）→ 非 HTML 标签
                return None;
            }
            TagState::ClosingSpace => {
                if c == '>' {
                    return Some(j);
                }
                if c.is_whitespace() {
                    continue;
                }
                return None;
            }
            TagState::AttrSpace => {
                if c == '>' {
                    return Some(j);
                }
                if c.is_whitespace() {
                    continue;
                }
                if c == '/' {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if c.is_ascii_alphabetic() || matches!(c, '_' | ':') {
                    state = TagState::AttrName;
                    continue;
                }
                return None;
            }
            TagState::AttrName => {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.') {
                    continue;
                }
                if c == '=' {
                    state = TagState::BeforeAttrValue;
                    continue;
                }
                if c == '>' {
                    return Some(j);
                }
                if c == '/' {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if c.is_whitespace() {
                    state = TagState::AfterAttrName;
                    continue;
                }
                return None;
            }
            TagState::AfterAttrName => {
                if c == '=' {
                    state = TagState::BeforeAttrValue;
                    continue;
                }
                if c == '>' {
                    return Some(j);
                }
                if c == '/' {
                    state = TagState::ClosingSpace;
                    continue;
                }
                if c.is_whitespace() {
                    continue;
                }
                if c.is_ascii_alphabetic() || matches!(c, '_' | ':') {
                    state = TagState::AttrName;
                    continue;
                }
                return None;
            }
            TagState::BeforeAttrValue => {
                if c.is_whitespace() {
                    continue;
                }
                if c == '"' {
                    if hint.no_double_quote {
                        return None;
                    }
                    state = TagState::QuotedValue('"');
                    continue;
                }
                if c == '\'' {
                    if hint.no_single_quote {
                        return None;
                    }
                    state = TagState::QuotedValue('\'');
                    continue;
                }
                if c == '<' || c == '>' {
                    return None;
                }
                state = TagState::UnquotedValue;
            }
            TagState::UnquotedValue => {
                if c == '>' {
                    return Some(j);
                }
                if c.is_whitespace() {
                    state = TagState::AttrSpace;
                    continue;
                }
                if matches!(c, '<' | '"' | '\'') {
                    return None;
                }
            }
            TagState::QuotedValue(q) => {
                if c == q {
                    state = TagState::AttrSpace;
                }
            }
        }
    }
    match state {
        TagState::QuotedValue('"') => hint.no_double_quote = true,
        TagState::QuotedValue('\'') => hint.no_single_quote = true,
        _ => hint.no_tag_close = true,
    }
    None
}

fn parse_tag_meta(chars: &[char], open: usize, close: usize) -> (String, bool) {
    let inner = &chars[open + 1..close];
    let mut name = String::new();
    let mut iter = inner.iter().skip_while(|c| c.is_whitespace()).peekable();
    let is_closing = if iter.peek() == Some(&&'/') {
        name.push('/');
        iter.next();
        true
    } else {
        false
    };
    for &c in iter {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
        } else {
            break;
        }
    }
    let self_closing = !is_closing
        && inner
            .iter()
            .rev()
            .find(|c| !c.is_whitespace())
            .is_some_and(|c| *c == '/');
    (name, self_closing)
}

/// 将表格 HTML 的字符切片切分为 `Tag` 与 `Text` token 序列（不 panic，畸形 HTML 容错且线性时间）。
pub(crate) fn scan_html_tokens(chars: &[char]) -> Vec<HtmlToken> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut text_start: Option<usize> = None;
    let mut hint = ScanHint::default();

    while i < chars.len() {
        if chars[i] == '<'
            && let Some(close) = find_html_tag_end_with_hint(chars, i, &mut hint)
        {
            if let Some(start) = text_start.take() {
                tokens.push(HtmlToken::Text { start, end: i });
            }
            let (name, self_closing) = parse_tag_meta(chars, i, close);
            tokens.push(HtmlToken::Tag {
                open: i,
                close,
                name,
                self_closing,
            });
            i = close + 1;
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
    }
    tokens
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
}
