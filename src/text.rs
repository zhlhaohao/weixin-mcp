//! 出站文本过滤：删参考资料节 → 删 [N] → 剥 Markdown → 分段。纯函数。
//!
//! 微信纯文本不渲染 Markdown；doclens 回复带 `## 参考资料` + `[N]` 引用，路径对微信用户无意义。
//!
//! 注意：`regex` crate 不支持 look-around 与 backreference，强调符号用逐字符扫描处理。

use std::sync::OnceLock;

use regex::Regex;

/// 单段上限（字符数）。超过按段落边界切；单段仍超则硬切。
pub const SEGMENT_CHARS: usize = 2000;

/// 删 `## 参考资料` 节：从该标题到下一个 `## `/`# ` 二级以上标题或文末。
/// regex 不支持 lookahead：用捕获组保留后续标题。
pub fn strip_references(md: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?ms)^##\s*参考资料\s*$.*?(?:^(#{1,2}\s.*)|\z)").unwrap());
    re.replace(md, "$1").into_owned()
}

/// 删 `[1]` `[1][2]` 形态的引用标记（只在非链接语境；`[text](url)` 不受影响）
pub fn strip_citations(md: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:\[\d+\])+").unwrap());
    re.replace_all(md, "").into_owned()
}

/// 剥 Markdown 装饰，保留文字
pub fn strip_markdown(md: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_fence = false;

    for raw in md.lines() {
        let t = raw.trim_start();
        // 围栏代码块：去围栏，留内容
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            lines.push(raw.to_string());
            continue;
        }
        let mut s = raw.to_string();

        // 行内代码（成对反引号）
        s = strip_inline_code(&s);

        // 标题前缀
        static HEAD: OnceLock<Regex> = OnceLock::new();
        s = HEAD.get_or_init(|| Regex::new(r"^#{1,6}\s+").unwrap()).replace(&s, "").into_owned();

        // 引用前缀
        static QUOTE: OnceLock<Regex> = OnceLock::new();
        s = QUOTE.get_or_init(|| Regex::new(r"^>\s?").unwrap()).replace(&s, "").into_owned();

        // 水平线（整行只有 - * _ 三种符号之一重复 ≥3 次）
        {
            let t = s.trim();
            if let Some(sym) = t.chars().next() {
                if (sym == '-' || sym == '*' || sym == '_')
                    && t.chars().all(|c| c == sym || c.is_whitespace())
                    && t.chars().filter(|c| *c == sym).count() >= 3
                {
                    continue;
                }
            }
        }

        // 删除线
        static STRIKE: OnceLock<Regex> = OnceLock::new();
        s = STRIKE.get_or_init(|| Regex::new(r"~~(.+?)~~").unwrap()).replace_all(&s, "$1").into_owned();

        // 粗体/斜体：逐字符扫描处理 ** __ * _
        s = strip_emphasis(&s);

        // 链接 [text](url) → text（url）；图片 ![alt](url) → [图片: alt]
        static IMG: OnceLock<Regex> = OnceLock::new();
        s = IMG.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\([^)]*\)").unwrap()).replace_all(&s, "[$1]").into_owned();
        static LINK: OnceLock<Regex> = OnceLock::new();
        s = LINK.get_or_init(|| Regex::new(r"\[([^\]]+)\]\(([^)]*)\)").unwrap()).replace_all(&s, "$1（$2）").into_owned();

        // 表格分隔行 |---|:--:|
        static TABLE_SEP: OnceLock<Regex> = OnceLock::new();
        if TABLE_SEP.get_or_init(|| Regex::new(r"^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$").unwrap()).is_match(&s) {
            continue;
        }

        // 列表符号：去掉 - * • 前缀；数字前缀保留
        static BULLET: OnceLock<Regex> = OnceLock::new();
        s = BULLET.get_or_init(|| Regex::new(r"^(\s*)[-*•]\s+").unwrap()).replace(&s, "$1").into_owned();

        // 表格竖线 → 空格
        if s.contains('|') {
            s = s.replace(" | ", "  ").replace('|', " ");
        }

        lines.push(s);
    }

    lines.join("\n")
}

/// 去掉成对反引号，保留内容
fn strip_inline_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            // 收集到下一个反引号
            let mut inner = String::new();
            let mut closed = false;
            for c2 in chars.by_ref() {
                if c2 == '`' {
                    closed = true;
                    break;
                }
                inner.push(c2);
            }
            if closed {
                out.push_str(&inner);
            } else {
                out.push('`');
                out.push_str(&inner);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 处理 **bold** / __bold__ / *italic* / _italic_（逐字符，避免 regex look-around）
fn strip_emphasis(s: &str) -> String {
    let b: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        // 转义跳过
        if c == '\\' && i + 1 < b.len() {
            out.push(b[i + 1]);
            i += 2;
            continue;
        }
        if c == '*' || c == '_' {
            // 数连续符号数
            let mut n = 0;
            while i + n < b.len() && b[i + n] == c {
                n += 1;
            }
            // 找闭合：连续 n 个同符号
            let mut j = i + n;
            let mut close = None;
            while j < b.len() {
                if b[j] == '\\' {
                    j += 2;
                    continue;
                }
                if b[j] == c {
                    let mut m = 0;
                    while j + m < b.len() && b[j + m] == c {
                        m += 1;
                    }
                    if m >= n {
                        close = Some(j);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            if let Some(cl) = close {
                // 两侧不能紧贴空白（避免 * 列表）
                let inner: String = b[i + n..cl].iter().collect();
                let inner_t = inner.trim();
                // 下划线在单词中间不算强调（snake_case / a_b_c）
                let word_inner = c == '_' && (
                    (i > 0 && b[i - 1].is_alphanumeric()) ||
                    (cl + n < b.len() && b[cl + n].is_alphanumeric())
                );
                if !inner_t.is_empty() && inner.starts_with(inner_t) && inner.ends_with(inner_t) && !word_inner {
                    out.push_str(inner_t);
                    i = cl + n;
                    continue;
                }
            }
            // 未闭合：原样输出符号
            for _ in 0..n {
                out.push(c);
            }
            i += n;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// 完整处理链
pub fn clean(md: &str) -> String {
    let s = strip_references(md);
    let s = strip_citations(&s);
    let s = strip_markdown(&s);
    // 压缩 3+ 空行为 2 行
    static BLANK: OnceLock<Regex> = OnceLock::new();
    let s = BLANK.get_or_init(|| Regex::new(r"\n{3,}").unwrap()).replace_all(&s, "\n\n").into_owned();
    s.trim().to_string()
}

/// 按段落分段，每段 ≤ `max` 字符。空文本返回空 vec。
pub fn segment(text: &str, max: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    for para in text.split("\n\n") {
        let para = para.trim();
        if para.is_empty() {
            continue;
        }
        if para.chars().count() <= max {
            out.push(para.to_string());
        } else {
            // 硬切：优先在换行处断，其次直切
            let mut buf = String::new();
            for line in para.split_inclusive('\n') {
                if buf.chars().count() + line.chars().count() > max && !buf.is_empty() {
                    out.push(std::mem::take(&mut buf).trim_end().to_string());
                }
                if line.chars().count() > max {
                    let mut chunk = String::new();
                    for ch in line.chars() {
                        if chunk.chars().count() >= max {
                            out.push(std::mem::take(&mut chunk));
                        }
                        chunk.push(ch);
                    }
                    buf.push_str(&chunk);
                } else {
                    buf.push_str(line);
                }
            }
            if !buf.trim().is_empty() {
                out.push(buf.trim_end().to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_section_removed() {
        let md = "结论是 A。\n\n## 参考资料\n1. 文档/x.md\n2. 文档/y.md\n";
        assert_eq!(clean(md), "结论是 A。");
        let md = "## 参考资料\n1. a.md\n## 后记\nbye";
        assert_eq!(strip_references(md), "## 后记\nbye");
        let md = "请参阅 参考资料 一节";
        assert_eq!(strip_references(md), md);
    }

    #[test]
    fn citations_removed_but_links_kept() {
        assert_eq!(strip_citations("结论[1][2]成立[3]。"), "结论成立。");
        assert_eq!(strip_citations("见 [文档](x.md)"), "见 [文档](x.md)");
    }

    #[test]
    fn markdown_stripped() {
        let md = "# 标题\n\n**粗体** 和 *斜体* 与 `code`\n\n- 项一\n- 项二\n\n1. 第一\n2. 第二\n\n> 引用\n\n```\nlet x = 1;\n```\n\n[链接](https://a.b) 和 ![图](x.png)\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n~~删~~\n\n---";
        let out = strip_markdown(md);
        assert!(out.contains("标题"), "{out}");
        assert!(out.contains("粗体") && !out.contains("**"), "{out}");
        assert!(out.contains("斜体") && !out.contains("*斜体*"), "{out}");
        assert!(out.contains("code") && !out.contains("`"), "{out}");
        assert!(out.contains("项一") && !out.contains("- 项一"), "{out}");
        assert!(out.contains("1. 第一"), "{out}");
        assert!(out.contains("引用") && !out.contains("> 引用"), "{out}");
        assert!(out.contains("let x = 1;") && !out.contains("```"), "{out}");
        assert!(out.contains("链接（https://a.b）"), "{out}");
        assert!(out.contains("[图]"), "{out}");
        assert!(!out.contains("---"), "{out}");
        assert!(out.contains("1  2") || out.contains("1 2"), "table cells kept: {out}");
        assert!(out.contains("删") && !out.contains("~~"), "{out}");
    }

    #[test]
    fn emphasis_edge_cases() {
        assert_eq!(strip_emphasis("a_b_c"), "a_b_c", "snake_case 不动");
        assert_eq!(strip_emphasis("*"), "*", "孤立符号不动");
        assert_eq!(strip_emphasis("**x**"), "x");
        assert_eq!(strip_emphasis("***x***"), "x");
        assert_eq!(strip_emphasis("__x__"), "x");
        assert_eq!(strip_emphasis("**x*"), "**x*", "未闭合原样");
        assert_eq!(strip_emphasis("* x"), "* x", "后有空格不算强调");
        assert_eq!(strip_emphasis("\\*not\\*"), "*not*", "转义保留符号");
    }

    #[test]
    fn segments_by_paragraph() {
        assert!(segment("", 100).is_empty());
        assert_eq!(segment("a\n\nb", 100), vec!["a", "b"]);
        let long = "x".repeat(2500);
        let segs = segment(&long, 2000);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].chars().count(), 2000);
        assert_eq!(segs[1].chars().count(), 500);
        let multi = format!("{}\n{}", "y".repeat(1500), "z".repeat(1500));
        let segs = segment(&multi, 2000);
        assert_eq!(segs, vec!["y".repeat(1500), "z".repeat(1500)]);
    }

    #[test]
    fn clean_full_chain() {
        let md = "**答案**：是[1]。\n\n## 参考资料\n1. a.md\n";
        assert_eq!(clean(md), "答案：是。");
    }
}
