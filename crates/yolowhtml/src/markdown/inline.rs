//! 行内渲染：强调、链接、图片、行内代码。

use super::*;

impl Renderer<'_> {
    /// 同类强调已经在外层包过（`<b><b>…`、`<b><strong>…`）就不再重复加标记：
    /// 层层嵌套的强调在 Markdown 里没有意义，只会输出满屏的 `*`。
    pub(super) fn emphasis(&self, node: NodeR<'_>, same: &[Tag], marker: &str, out: &mut String) {
        // 最多往上看 32 层：病态的十万层行内嵌套里没有块级元素，不设上限就成了平方复杂度
        let nested = node
            .ancestors()
            .take(32)
            .take_while(|a| a.tag().is_none_or(|t| !is_block_tag(t)))
            .any(|a| a.tag().is_some_and(|t| same.contains(&t)));
        if nested {
            self.inline_children_into(node, out);
        } else if let Some(first) = node.first_child()
            && first.next_sibling().is_none()
            && let Some(t) = first.as_text()
            && escape::is_clean_md_ascii(t.as_bytes())
        {
            let trimmed = t.trim_matches(' ');
            if trimmed.is_empty() {
                out.push_str(t);
            } else {
                if t.starts_with(' ') {
                    out.push(' ');
                }
                out.push_str(marker);
                out.push_str(trimmed);
                out.push_str(marker);
                if t.ends_with(' ') {
                    out.push(' ');
                }
            }
        } else {
            let inner = self.inline_children(node);
            push_wrapped(&inner, marker, out);
        }
    }

    pub(super) fn inline_children(&self, node: NodeR<'_>) -> String {
        let mut s = String::new();
        self.inline_children_into(node, &mut s);
        s
    }

    pub(super) fn inline_children_into(&self, node: NodeR<'_>, out: &mut String) {
        for child in node.children() {
            if !self.skip(&child) {
                self.inline_into(child, out);
            }
        }
    }

    /// 行内渲染，直接写进 `out`；只有需要包裹的元素（加粗、链接等）才先渲染到临时串。
    pub(super) fn inline_into(&self, node: NodeR<'_>, out: &mut String) {
        if let Some(t) = node.as_text() {
            push_text(t, out, self.skipper.has_math());
            return;
        }
        let Some(el) = element(&node) else {
            return;
        };
        if let Some(m) = self.math(&node) {
            if let Math::Tex(tex, display) = m {
                let d = if display { "$$" } else { "$" };
                out.push_str(d);
                out.push_str(&tex);
                out.push_str(d);
            }
            return;
        }
        if self.skip(&node) {
            return;
        }
        match el.tag() {
            Tag::Br => out.push('\n'),
            Tag::Wbr => {}
            Tag::Img => self.push_image(el, out),
            Tag::Strong | Tag::B => self.emphasis(node, &[Tag::Strong, Tag::B], "**", out),
            Tag::Em | Tag::I => self.emphasis(node, &[Tag::Em, Tag::I], "*", out),
            Tag::Del | Tag::S | Tag::Strike => {
                self.emphasis(node, &[Tag::Del, Tag::S, Tag::Strike], "~~", out)
            }
            Tag::Code | Tag::Kbd | Tag::Samp | Tag::Tt => self.push_code_node(&node, out),
            Tag::A => self.push_link(node, el, out),
            // `<q>` 的引号由呈现层加（HTML 标准 §15.3.4 的 `quotes`），作者不写；去掉标签时补上。
            // 外层用双引号、里层用单引号，和英文默认的引号层级一致
            Tag::Q => {
                let depth = node.ancestors().filter(|a| a.tag() == Some(Tag::Q)).count();
                let (open, close) = if depth % 2 == 0 {
                    ('“', '”')
                } else {
                    ('‘', '’')
                };
                out.push(open);
                self.inline_children_into(node, out);
                out.push(close);
            }
            t if is_block_tag(t) => {
                out.push(' ');
                self.inline_children_into(node, out);
                out.push(' ');
            }
            _ => self.inline_children_into(node, out),
        }
    }

    pub(super) fn push_link(&self, node: NodeR<'_>, el: Element<'_>, out: &mut String) {
        let Some(href) = el.attr("href").map(str::trim) else {
            self.inline_children_into(node, out);
            return;
        };
        if href.is_empty()
            || href.starts_with('#')
            || href
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case("javascript:"))
        {
            self.inline_children_into(node, out);
            return;
        }
        // 绝大多数正文链接是单文本节点（如 Wikipedia 词条链接 `<a href="...">Word</a>`）：
        // 干净 ASCII 时零堆分配直写 `out`。
        if let Some(first) = node.first_child()
            && first.next_sibling().is_none()
            && let Some(t) = first.as_text()
            && is_clean_md_ascii(t.as_bytes())
        {
            let trimmed = t.trim_matches(' ');
            if trimmed.is_empty() {
                return;
            }
            if t.starts_with(' ') {
                out.push(' ');
            }
            out.push('[');
            out.push_str(trimmed);
            out.push_str("](");
            self.push_resolved(href, out);
            out.push(')');
            if t.ends_with(' ') {
                out.push(' ');
            }
            return;
        }
        let inner = self.inline_children(node);
        if inner.split_whitespace().next().is_none() {
            return;
        }
        let (lead, trail) = edges(&inner);
        out.push_str(lead);
        out.push('[');
        push_single_line(&inner, out);
        out.push_str("](");
        self.push_resolved(href, out);
        out.push(')');
        out.push_str(trail);
    }

    pub(super) fn push_image(&self, el: Element<'_>, out: &mut String) {
        let Some(src) = image_src(el, self.keep_data_images) else {
            return;
        };
        out.push_str("![");
        if let Some(alt_raw) = el.attr("alt")
            && !alt_raw.is_empty()
        {
            let collapsed = collapse_whitespace(alt_raw);
            let mut first = true;
            for w in collapsed.split_whitespace() {
                if !first {
                    out.push(' ');
                }
                first = false;
                if w.as_bytes().iter().any(|&b| b == b'[' || b == b']') {
                    for c in w.chars() {
                        if c != '[' && c != ']' {
                            out.push(c);
                        }
                    }
                } else {
                    out.push_str(w);
                }
            }
        }
        out.push_str("](");
        if self.keep_data_images
            && src
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
        {
            out.push_str(src);
        } else {
            self.push_resolved(src, out);
        }
        if let Some(title_raw) = el.attr("title")
            && !title_raw.is_empty()
        {
            let title = single_line(&collapse_whitespace(title_raw));
            if !title.is_empty() {
                out.push_str(" \"");
                for c in title.chars() {
                    if c == '\\' || c == '"' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
        }
        out.push(')');
    }

    /// 行内代码节点单次写进临时缓冲：多数 `<code>` 只有单个 ASCII 文本子节点，免两次 String 分配。
    fn push_code_node(&self, node: &NodeR<'_>, out: &mut String) {
        if let Some(first) = node.first_child()
            && first.next_sibling().is_none()
            && let Some(t) = first.as_text()
            && t.is_ascii()
        {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return;
            }
            let simple_ws = !trimmed
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r'))
                && !trimmed.contains("  ");
            if simple_ws {
                push_inline_code(trimmed, out);
                return;
            }
        }
        push_inline_code(&collapse_whitespace(&raw_text(node)), out);
    }

    fn push_resolved(&self, href: &str, out: &mut String) {
        let write_escaped = |s: &str, out: &mut String| {
            if !s
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, b' ' | b'(' | b')'))
            {
                out.push_str(s);
                return;
            }
            for c in s.chars() {
                match c {
                    ' ' => out.push_str("%20"),
                    '(' => out.push_str("%28"),
                    ')' => out.push_str("%29"),
                    _ => out.push(c),
                }
            }
        };
        match self.base {
            None => {
                // 无 scheme 的相对路径（`/`、`./` 或 `/` 先于 `:`）`Url::parse` 必然失败，直接跳过解析。
                let has_scheme = href
                    .as_bytes()
                    .iter()
                    .take_while(|&&b| !matches!(b, b'/' | b'?' | b'#'))
                    .any(|&b| b == b':');
                if !has_scheme {
                    write_escaped(href, out);
                    return;
                }
                match Url::parse(href) {
                    Ok(u) => write_escaped(u.as_str(), out),
                    Err(_) => write_escaped(href, out),
                }
            }
            Some(base) => {
                // 常见干净根相对路径 `/path`（无 `//`、`/.`、`%`（防 `%2e` 路径归一化分歧）、`'`（防 WHATWG query 编码分歧））：
                // 直接拼 origin，免 `Url::join` 与堆分配。
                if href.starts_with('/')
                    && !href.starts_with("//")
                    && matches!(base.scheme(), "http" | "https")
                    && base.username().is_empty()
                    && base.password().is_none()
                    && let Some(host) = base.host_str()
                    && !href.contains("/.")
                    && href.as_bytes().iter().all(|&b| {
                        b.is_ascii_alphanumeric()
                            || matches!(
                                b,
                                b'/' | b'-'
                                    | b'_'
                                    | b'.'
                                    | b'~'
                                    | b':'
                                    | b'@'
                                    | b'!'
                                    | b'$'
                                    | b'&'
                                    | b'*'
                                    | b'+'
                                    | b','
                                    | b';'
                                    | b'='
                                    | b'?'
                                    | b'#'
                            )
                    })
                {
                    out.push_str(base.scheme());
                    out.push_str("://");
                    out.push_str(host);
                    if let Some(port) = base.port() {
                        use std::fmt::Write;
                        let _ = write!(out, ":{port}");
                    }
                    out.push_str(href);
                    return;
                }
                match base.join(href) {
                    Ok(u) => write_escaped(u.as_str(), out),
                    Err(_) => write_escaped(href, out),
                }
            }
        }
    }
}

pub(super) fn class_contains_el(el: Element<'_>, needle: &str) -> bool {
    el.attr("class")
        .is_some_and(|class| crate::classes::contains_ascii_ci(class, needle))
}

/// 图片地址。懒加载的图片 `src` 常是空的或 `data:` 占位图，真实地址在 `data-src`、
/// `data-lazy-src`、`data-original` 或 `srcset` 里；默认不输出 `data:` 地址。
pub(super) fn image_src(el: Element<'_>, keep_data_images: bool) -> Option<&str> {
    let usable = |s: &&str| {
        let s = *s;
        if s.is_empty() || s.starts_with('#') {
            return false;
        }
        // 快路径：常见 http/https/相对路径直接放行，免每张图走一遍完整 Url::parse
        if s.starts_with('/') || s.starts_with('.') {
            return true;
        }
        if s.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
            || s.get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        {
            return true;
        }
        if s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) {
            return keep_data_images;
        }
        // 无 scheme（不含 ':' 或 '/' 先于 ':'）必为相对路径，Url::parse 返回 Err → true
        let has_scheme = s
            .as_bytes()
            .iter()
            .take_while(|&&b| !matches!(b, b'/' | b'?' | b'#'))
            .any(|&b| b == b':');
        if !has_scheme {
            return true;
        }
        match Url::parse(s) {
            Ok(u) => {
                matches!(u.scheme(), "http" | "https") || (keep_data_images && u.scheme() == "data")
            }
            Err(_) => true,
        }
    };
    ["src", "data-src", "data-lazy-src", "data-original"]
        .iter()
        .filter_map(|a| el.attr(a).map(str::trim))
        .find(usable)
        .or_else(|| {
            ["srcset", "data-srcset", "data-lazy-srcset"]
                .iter()
                .filter_map(|a| el.attr(a))
                .filter_map(|v| crate::links::srcset(v).first().map(|c| c.0))
                .find(usable)
        })
}

pub(super) fn edges(s: &str) -> (&'static str, &'static str) {
    let lead = if s.starts_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    let trail = if s.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    (lead, trail)
}

fn push_wrapped(inner: &str, marker: &str, out: &mut String) {
    if inner.split_whitespace().next().is_none() {
        out.push_str(inner);
        return;
    }
    let (lead, trail) = edges(inner);
    out.push_str(lead);
    out.push_str(marker);
    push_single_line(inner, out);
    out.push_str(marker);
    out.push_str(trail);
}

fn push_inline_code(text: &str, out: &mut String) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !text.as_bytes().contains(&b'`') {
        out.push('`');
        out.push_str(text);
        out.push('`');
        return;
    }
    let mut tick_count = 1usize;
    let mut ticks = String::from("`");
    while text.contains(&ticks) {
        tick_count += 1;
        ticks.push('`');
    }
    let pad = text.starts_with('`') || text.ends_with('`');
    for _ in 0..tick_count {
        out.push('`');
    }
    if pad {
        out.push(' ');
    }
    out.push_str(text);
    if pad {
        out.push(' ');
    }
    for _ in 0..tick_count {
        out.push('`');
    }
}

/// 折叠成一行：换行和连续空格都变成单个空格，去掉首尾空白。
pub(super) fn single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_single_line(s, &mut out);
    out
}

pub(super) fn push_single_line(s: &str, out: &mut String) {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return;
    }
    // 绝大多数文本节点已经过 `push_text` 折叠成单空格：无控制空白且无双空格时一次 memcpy 写完。
    if trimmed.is_ascii() {
        let b = trimmed.as_bytes();
        let mut prev_sp = false;
        let mut clean = true;
        for &c in b {
            if c == b' ' {
                if prev_sp {
                    clean = false;
                    break;
                }
                prev_sp = true;
            } else if c < b' ' {
                clean = false;
                break;
            } else {
                prev_sp = false;
            }
        }
        if clean {
            out.push_str(trimmed);
            return;
        }
    }
    for (i, w) in trimmed.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(w);
    }
}
