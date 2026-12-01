// file-length-ok: 单一职责 Skipper 跳过规则与可见统计缓存模块（v0.1.3 基线已 1000 行）
//! 只取正文时的跳过规则：去掉导航、页眉页脚、侧边栏、链接密集块这类页面框架。

use std::cell::{Cell, OnceCell};

use yolowhtml_dom::{Element, Html, Tag};

use crate::dom::{NodeR, element, is_hidden, is_non_content_tag, short_text};
use crate::markdown::is_block_tag;

use crate::classes::{JUMP, NEG, POS, SKIP_ROLES, STRICT, is_main_landmark, token_class};

/// 正文被删过头时放宽规则的程度。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relax {
    None,
    /// 软跳过规则只留链接块：菜单、页脚链接还删，按类名、role、页头删的块放回来。
    LinkBlocks,
    /// 只保留硬跳过和 `<nav>`、`<aside>`、`<footer>`。
    All,
    /// 在 `All` 的基础上连隐藏元素也保留：服务端渲染的单页应用常把整页内容包在 `display:none` 里
    /// 等脚本显示。只在前面几级的结果几乎为空时才用。
    Hidden,
}

/// 决定渲染时要整棵跳过的子树。
///
/// 两类规则：
/// - 硬跳过：脚本、样式、隐藏元素，以及只取正文时的 `<nav>`、`<aside>`、`<footer>`；
/// - 软跳过（只取正文时）：带导航的 `<header>`、导航类 `role`、类名或 id 命中噪声词、
///   链接密集的块（没打标签的菜单、相关推荐、页脚链接）。
///   软跳过的元素如果装着全页大部分文字，说明它其实是正文的外层容器，不跳过。
pub(crate) struct Skipper {
    only_main: bool,
    /// 页面里可能有公式（源码里出现过 math、MathJax、mjx-）：没有时渲染器不逐个元素检查公式。
    has_math: bool,
    /// 文章模式：文章主体里也删链接列表，评论、标签、署名这类块也算框架。
    strict: bool,
    /// 文章模式下，按严格规则删掉的块最多能有多少非链接文字（主体的一部分）：大块的不删，
    /// 免得类名凑巧命中（`meta`、`slide`）把正文删掉。
    strict_max_chars: usize,

    relaxed: Relax,
    total_chars: usize,
    protect_chars: usize,
    /// 按节点下标索引；只取正文时才计算。
    visible: Vec<Visible>,
    /// 子树里（不含自身）有没有块级元素，按节点下标索引。
    has_block: Vec<bool>,
    /// 文字节点的非空白字符数，构造时数一次，后面各遍按下标直接查（[`Self::text_chars`]）；
    /// 硬跳过子树里的文字和整页模式下不数，记为 [`UNCOUNTED_TEXT`]。
    text_counts: Vec<u32>,
    /// 跳过判断的缓存，两种模式各占两位（见 [`Verdict`]）：低两位是默认规则，0 未算、1 不跳过、
    /// 2 跳过；高两位是文章模式，另有 3 表示"只在块足够小时跳过"。文章模式的结论和主体大小
    /// （[`Self::strict_max_chars`]）无关，只有第 3 种要按当前上限比一次，所以换文章主体、
    /// 在两种模式间切换都不用清缓存。
    cache: Vec<Cell<u8>>,
    /// class/id 的分类（[`token_class`]），和模式无关，每个节点只算一次；[`UNKNOWN`] 表示还没算。
    classes: Vec<Cell<u8>>,
    /// [`crate::features`] 的特征位，每个节点只算一次；`u32::MAX` 表示还没算。
    features: Vec<Cell<u32>>,
    attachments: Vec<Cell<u8>>,
    order: Vec<yolowhtml_dom::NodeId>,
    /// 先序区间编号和标题表（[`crate::outline`]）：只有文章模式找标题时才用到，第一次查询时才建，
    /// 不走文章模式的页面不多遍历这一遍。`outline_spare` 是从工作区拿来、等着复用的分配。
    outline: OnceCell<crate::outline::Outline>,
    outline_spare: Cell<Option<crate::outline::Outline>>,
    /// 在不在正文区、子树里有没有 nav：按需计算并记住。
    landmarks: OnceCell<crate::landmarks::Landmarks>,
}

/// 一个元素的跳过结论（见 [`Skipper::verdict`]），带着原因供 [`Skipper::reason`] 诊断用。
#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Verdict {
    Keep,
    Skip(&'static str),
    /// 文章模式的"文章杂项"：块的非链接文字不超过主体上限时才跳过。
    IfSmall(&'static str),
}

impl Verdict {
    const KEEP: u8 = 1;
    const SKIP: u8 = 2;
    const IF_SMALL: u8 = 3;

    fn code(self) -> u8 {
        match self {
            Verdict::Keep => Self::KEEP,
            Verdict::Skip(_) => Self::SKIP,
            Verdict::IfSmall(_) => Self::IF_SMALL,
        }
    }
}

impl From<Result<Option<&'static str>, &'static str>> for Verdict {
    fn from(r: Result<Option<&'static str>, &'static str>) -> Self {
        match r {
            Ok(None) => Verdict::Keep,
            Ok(Some(why)) => Verdict::Skip(why),
            Err(why) => Verdict::IfSmall(why),
        }
    }
}

/// Reusable per-worker vectors indexed by DOM node id.
#[derive(Default)]
pub(crate) struct Scratch {
    visible: Vec<Visible>,
    has_block: Vec<bool>,
    text_counts: Vec<u32>,
    cache: Vec<Cell<u8>>,
    classes: Vec<Cell<u8>>,
    features: Vec<Cell<u32>>,
    attachments: Vec<Cell<u8>>,
    order: Vec<yolowhtml_dom::NodeId>,
    outline: crate::outline::Outline,
}

/// 子树里可见文字的统计，只排除硬跳过的内容。构造 Skipper 时自底向上一次算好。
/// 紧致 32 字节（恰好半条缓存行，输入上限 `MAX_INPUT_LEN = 1 GiB < u32::MAX`）。
#[derive(Default, Clone, Copy)]
struct Visible {
    chars: u32,
    link_chars: u32,
    links: u32,
    /// 子树内可见元素标签数（含自身；供 CETD 文本密度 C_v / T_v 使用）。
    tags: u32,
    images: u32,
    /// 包着图片的链接数（缩略图、卡片）。
    img_links: u32,
    /// 有文字的链接数，和其中文字不到 10 个字符的（"更多"、"分享"这类）。
    text_links: u32,
    short_links: u32,
}

const UNKNOWN: u8 = 0xFF;

/// 文章模式的严格规则只删非链接文字不到主体这个比例的块。
const STRICT_MAX_SHARE: f64 = 0.3;

/// 软跳过的元素文字量达到全页的这个比例时，视为正文容器。
const PROTECT_SHARE: f64 = 0.4;
/// 文字太少的页面不做保护，免得导航因为"占比高"被留下。
const PROTECT_MIN_CHARS: usize = 200;
/// `<nav>`、`<aside>`、`<footer>` 装着全页这个比例以上的文字、链接文字又不到这个比例时，
/// 是整页的外层容器，不当页面框架。
const WRAPPER_SHARE: f64 = 0.7;
const WRAPPER_MAX_LINK_SHARE: f64 = 0.5;
/// 链接密集块：至少这么多个链接，且链接文字占比不低于这个比例。
const LINK_BLOCK_MIN_LINKS: usize = 3;
const LINK_BLOCK_MIN_SHARE: f64 = 0.8;
/// 菜单的链接文字短，内容卡片的链接文字是整句标题：平均链接文字超过这个长度就不算链接块。
/// 一半以上的链接包着图片（相册、商品卡片）也不算。
const LINK_BLOCK_MAX_AVG_CHARS: f64 = 20.0;

/// "Skip to content"、"Jump to content" 这类页内跳转链接。
fn is_skip_link(node: &NodeR<'_>, el: Element<'_>) -> bool {
    if !el.has_attrs()
        || !el
            .attr("href")
            .is_some_and(|h| h.trim_start().starts_with('#'))
    {
        return false;
    }
    if token_class(el) & JUMP != 0 {
        return true;
    }
    // 最长匹配前缀 "skip navigation" 为 15 字节（中文 "跳转到" 9 字节），用栈缓冲零堆分配收集前缀。
    let mut buf = [0u8; 24];
    let mut len = 0usize;
    let mut started = false;
    'outer: for d in node.descendants() {
        let Some(t) = d.as_text() else { continue };
        for c in t.chars() {
            if !started {
                if c.is_whitespace() {
                    continue;
                }
                // 快速否决绝大多数锚点链接（如 Wikipedia `[1]`、章节号等）
                if !matches!(c, 's' | 'S' | 'j' | 'J' | '跳') {
                    return false;
                }
                started = true;
            }
            if c.is_ascii() {
                buf[len] = (c as u8).to_ascii_lowercase();
                len += 1;
            } else {
                let mut enc = [0u8; 4];
                let s = c.encode_utf8(&mut enc);
                if len + s.len() > buf.len() {
                    break 'outer;
                }
                buf[len..len + s.len()].copy_from_slice(s.as_bytes());
                len += s.len();
            }
            if len >= 16 {
                break 'outer;
            }
        }
    }
    let prefix = &buf[..len];
    [
        b"skip to".as_slice(),
        b"skip navigation".as_slice(),
        b"jump to".as_slice(),
        "跳到".as_bytes(),
        "跳转到".as_bytes(),
        "跳至".as_bytes(),
    ]
    .iter()
    .any(|p| prefix.starts_with(p))
}

fn is_hard_skip(node: &NodeR<'_>) -> bool {
    node.tag().is_some_and(is_non_content_tag) && !is_text_button(node) || is_hidden(node)
}

/// 按钮文字超过这么多（非空白字符）就算正文；短的是"菜单""搜索""提交"这类控件。
const TEXT_BUTTON_MIN_CHARS: usize = 15;

/// 装着成段文字的按钮（手风琴标题、整块可点的卡片）：文字照常显示，算正文。
fn is_text_button(node: &NodeR<'_>) -> bool {
    node.tag() == Some(Tag::Button) && !short_text(node, TEXT_BUTTON_MIN_CHARS)
}

/// 手风琴、折叠块的标题（WAI-ARIA 的 disclosure 模式：`aria-expanded`、`aria-controls`
/// 指向它展开的内容），文字够长（同 [`TEXT_BUTTON_MIN_CHARS`]）：它是下面那段内容的小标题，
/// 和 `<details>` 的 `<summary>` 一样。文章模式删按钮时不删它。
pub(crate) fn is_disclosure_header(node: &NodeR<'_>) -> bool {
    is_text_button(node)
        && element(node).is_some_and(|el| {
            el.attr("aria-expanded").is_some() || el.attr("aria-controls").is_some()
        })
}

/// 永远不产出正文、且内部不会产生需渲染 HTML 块级后代的惰性标签（连 `Relax::Hidden` 也跳过）。
#[inline]
fn is_inert_non_content_tag(tag: Tag) -> bool {
    use Tag::*;
    matches!(
        tag,
        Script
            | Style
            | Noscript
            | Template
            | Head
            | Title
            | Meta
            | Link
            | Iframe
            | Svg
            | Canvas
            | Object
            | Embed
            | Select
            | Option
            | Textarea
            | Math
    )
}

/// 仅对被硬跳过（如 `display:none`）但可能在 `Relax::Hidden` 兜底时重新渲染的子树计算 `has_block`，
/// 跳过全部 `is_hidden`、`visible` 统计和 `count_non_whitespace`。
fn fill_has_block_subtree(
    html: &Html<'_>,
    root_id: yolowhtml_dom::NodeId,
    has_block: &mut [bool],
    sub_stack: &mut Vec<yolowhtml_dom::NodeId>,
    sub_post: &mut Vec<yolowhtml_dom::NodeId>,
) {
    sub_stack.clear();
    sub_post.clear();
    sub_stack.push(root_id);
    while let Some(id) = sub_stack.pop() {
        let node = html.get(id);
        sub_post.push(id);
        for child in node.children() {
            if let Some(tag) = child.tag()
                && !is_inert_non_content_tag(tag)
            {
                sub_stack.push(child.id());
            }
        }
    }
    for &id in sub_post.iter().rev() {
        let node = html.get(id);
        let mut block = false;
        for child in node.children() {
            let Some(tag) = child.tag() else { continue };
            block |= is_block_tag(tag) || has_block[child.id().index()];
            if block {
                break;
            }
        }
        has_block[id.index()] = block;
    }
}

/// 剪枝先序遍历 + 自底向上一遍算出每个可见元素的文字统计和"有没有块级后代"。
/// 惰性非正文子树（`<head>`/`<script>`/`<style>`/`<svg>`/`<template>` 等）与硬跳过子树
/// 不进入 `order`，后续 `Outline`、CETD 密度与重复兄弟扫描也一并跳过这些死子树。
fn compute(
    html: &Html<'_>,
    only_main: bool,
    mut visible: Vec<Visible>,
    mut has_block: Vec<bool>,
    mut text_counts: Vec<u32>,
    mut order: Vec<yolowhtml_dom::NodeId>,
) -> (
    Vec<Visible>,
    Vec<bool>,
    Vec<u32>,
    Vec<yolowhtml_dom::NodeId>,
) {
    let n = html.len();
    order.clear();
    visible.clear();
    if only_main {
        visible.resize(n, Visible::default());
    }
    has_block.clear();
    has_block.resize(n, false);
    text_counts.clear();
    if only_main {
        text_counts.resize(n, UNCOUNTED_TEXT);
    }

    let mut stack = Vec::with_capacity(64);
    let mut sub_stack = Vec::new();
    let mut sub_post = Vec::new();
    stack.push(html.root().id());
    while let Some(id) = stack.pop() {
        let node = html.get(id);
        if let Some(tag) = node.tag() {
            if is_inert_non_content_tag(tag) {
                continue;
            }
            if only_main && is_hard_skip(&node) {
                fill_has_block_subtree(html, id, &mut has_block, &mut sub_stack, &mut sub_post);
                continue;
            }
            order.push(id);
        }
        let base = stack.len();
        for child in node.children() {
            if child.is_element() {
                stack.push(child.id());
            }
        }
        stack[base..].reverse();
    }

    for &id in order.iter().rev() {
        let node = html.get(id);
        let idx = id.index();
        let mut v = Visible {
            tags: u32::from(only_main),
            ..Visible::default()
        };
        let mut block = false;
        for child in node.children() {
            if let Some(t) = child.as_text() {
                if only_main {
                    let k = crate::dom::count_non_whitespace(t);
                    v.chars = v.chars.saturating_add(k as u32);
                    text_counts[child.id().index()] = k.min(UNCOUNTED_TEXT as usize - 1) as u32;
                }
                continue;
            }
            let Some(tag) = child.tag() else { continue };
            let c = child.id().index();
            block |= is_block_tag(tag) || has_block[c];
            if only_main {
                let cv = visible[c];
                v.chars = v.chars.saturating_add(cv.chars);
                v.tags = v.tags.saturating_add(cv.tags);
                v.images = v
                    .images
                    .saturating_add(cv.images + u32::from(tag == Tag::Img));
                if tag == Tag::A {
                    v.link_chars = v.link_chars.saturating_add(cv.chars);
                    v.links = v.links.saturating_add(1);
                    v.img_links = v.img_links.saturating_add(u32::from(cv.images > 0));
                    v.text_links = v.text_links.saturating_add(u32::from(cv.chars > 0));
                    v.short_links = v
                        .short_links
                        .saturating_add(u32::from(cv.chars > 0 && cv.chars < 10));
                } else {
                    v.link_chars = v.link_chars.saturating_add(cv.link_chars);
                    v.links = v.links.saturating_add(cv.links);
                    v.img_links = v.img_links.saturating_add(cv.img_links);
                    v.text_links = v.text_links.saturating_add(cv.text_links);
                    v.short_links = v.short_links.saturating_add(cv.short_links);
                }
            }
        }
        has_block[idx] = block;
        if only_main {
            visible[idx] = v;
        }
    }
    (visible, has_block, text_counts, order)
}

/// [`Skipper::text_counts`] 里"没有数过"的标记。
const UNCOUNTED_TEXT: u32 = u32::MAX;

impl Skipper {
    pub(crate) fn new_with_scratch(
        html: &Html<'_>,
        only_main: bool,
        scratch: &mut Scratch,
    ) -> Self {
        let body = html.body();
        let (visible, has_block, text_counts, order) = compute(
            html,
            only_main,
            std::mem::take(&mut scratch.visible),
            std::mem::take(&mut scratch.has_block),
            std::mem::take(&mut scratch.text_counts),
            std::mem::take(&mut scratch.order),
        );
        let total = visible
            .get(body.id().index())
            .map_or(0, |v| v.chars as usize);
        let outline_spare = Cell::new(Some(std::mem::take(&mut scratch.outline)));
        let n = html.len();
        let mut cache = std::mem::take(&mut scratch.cache);
        cache.clear();
        cache.resize_with(n, || Cell::new(0));
        let mut classes = std::mem::take(&mut scratch.classes);
        classes.clear();
        let mut features = std::mem::take(&mut scratch.features);
        features.clear();
        let mut attachments = std::mem::take(&mut scratch.attachments);
        attachments.clear();
        if only_main {
            classes.resize_with(n, || Cell::new(UNKNOWN));
            features.resize_with(n, || Cell::new(u32::MAX));
            attachments.resize_with(n, || Cell::new(0));
        }
        Self {
            only_main,
            strict: false,
            strict_max_chars: 0,

            relaxed: Relax::None,
            has_math: true,
            total_chars: total,
            protect_chars: ((total as f64 * PROTECT_SHARE) as usize).max(PROTECT_MIN_CHARS),
            visible,
            has_block,
            text_counts,
            cache,
            classes,
            features,
            attachments,
            order,
            outline: OnceCell::new(),
            outline_spare,
            landmarks: OnceCell::new(),
        }
    }

    fn landmarks(&self, node: &NodeR<'_>) -> &crate::landmarks::Landmarks {
        self.landmarks
            .get_or_init(|| crate::landmarks::Landmarks::new(node.document().len()))
    }

    pub(crate) fn recycle(self, scratch: &mut Scratch) {
        if [
            self.visible.capacity(),
            self.has_block.capacity(),
            self.text_counts.capacity(),
            self.cache.capacity(),
            self.classes.capacity(),
            self.features.capacity(),
            self.attachments.capacity(),
            self.order.capacity(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
            > 16 * 1024
        {
            *scratch = Scratch::default();
            return;
        }
        scratch.visible = self.visible;
        scratch.has_block = self.has_block;
        scratch.text_counts = self.text_counts;
        scratch.cache = self.cache;
        scratch.classes = self.classes;
        scratch.features = self.features;
        scratch.attachments = self.attachments;
        scratch.order = self.order;
        scratch.outline = self
            .outline
            .into_inner()
            .or_else(|| self.outline_spare.take())
            .unwrap_or_default();
    }

    /// 节点 class/id 的分类，带缓存（无 class/id 属性时 O(1) 短路返回 0）。
    fn classes_with_attrs(
        &self,
        node: &NodeR<'_>,
        tag: Tag,
        class_attr: Option<&str>,
        id_attr: Option<&str>,
    ) -> u8 {
        if class_attr.is_none() && id_attr.is_none() {
            return 0;
        }
        let cell = &self.classes[node.id().index()];
        let c = cell.get();
        if c != UNKNOWN {
            return c;
        }
        // 小标题按自己文字生成的锚点 id（`id="related-work"`）不当类名看，见 is_text_slug
        let id = id_attr.filter(|id| {
            !(matches!(
                tag,
                Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6
            ) && crate::classes::is_text_slug(id, &node.text()))
        });
        let c = crate::classes::token_class_of(class_attr, id);
        cell.set(c);
        c
    }

    /// 节点 class/id 的分类，带缓存。
    fn classes(&self, node: &NodeR<'_>, el: Element<'_>) -> u8 {
        if !el.has_attrs() {
            return 0;
        }
        let cell = &self.classes[node.id().index()];
        let c = cell.get();
        if c != UNKNOWN {
            return c;
        }
        let (mut class_attr, mut id_attr) = (None, None);
        for (name, value) in el.attrs() {
            match name {
                "class" => {
                    class_attr.get_or_insert(value);
                }
                "id" => {
                    id_attr.get_or_insert(value);
                }
                _ => {}
            }
        }
        let c = if class_attr.is_none() && id_attr.is_none() {
            0
        } else {
            let id = id_attr.filter(|id| {
                !(matches!(
                    el.tag(),
                    Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6
                ) && crate::classes::is_text_slug(id, &node.text()))
            });
            crate::classes::token_class_of(class_attr, id)
        };
        cell.set(c);
        c
    }

    /// 元素的 class/id 特征位（见 [`crate::features`]），带缓存；文本或无属性元素为 0。
    pub(crate) fn features(&self, node: &NodeR<'_>) -> u32 {
        let Some(el) = node.as_element() else {
            return 0;
        };
        if !el.has_attrs() {
            return 0;
        }
        let cell = &self.features[node.id().index()];
        let f = cell.get();
        if f != u32::MAX {
            return f;
        }
        let f = crate::features::compute(el);
        cell.set(f);
        f
    }

    /// class/id 是评论区。
    pub(crate) fn is_comments(&self, node: &NodeR<'_>) -> bool {
        self.features(node) & crate::features::COMMENTS != 0
    }

    /// 打开或关掉文章模式。`root_chars` 是文章主体的非链接文字数，用来给严格规则设上限。
    /// 判断缓存按模式分开存、并且和上限无关（见 [`Self::cache`]），这里不用清。
    pub(crate) fn set_strict(&mut self, strict: bool, root_chars: usize) {
        self.strict = strict;
        self.strict_max_chars = (root_chars as f64 * STRICT_MAX_SHARE) as usize;
    }

    /// 先序区间编号和标题表。
    pub(crate) fn outline(&self, html: &Html<'_>) -> &crate::outline::Outline {
        self.outline.get_or_init(|| {
            let mut o = self.outline_spare.take().unwrap_or_default();
            o.rebuild(html, &self.order);
            o
        })
    }

    /// 文字节点 `node`（内容是 `text`）的非空白字符数：构造时数过就直接查表，否则现数。
    pub(crate) fn text_chars(&self, node: &NodeR<'_>, text: &str) -> usize {
        match self.text_counts.get(node.id().index()) {
            Some(&k) if k != UNCOUNTED_TEXT => k as usize,
            _ => crate::dom::count_non_whitespace(text),
        }
    }

    /// 子树里不在链接里的可见文字数：正文的量，菜单和链接列表不算。
    pub(crate) fn content_chars(&self, node: &NodeR<'_>) -> usize {
        self.visible
            .get(node.id().index())
            .map_or(0, |v| v.chars.saturating_sub(v.link_chars) as usize)
    }

    /// 页面可见文字的总字符数（只排除硬跳过的内容）。
    pub(crate) fn total_chars(&self) -> usize {
        self.total_chars
    }

    /// 放宽软跳过规则，用于正文被删过头时的重试。
    pub(crate) fn relax(&mut self, level: Relax) {
        self.relaxed = level;
        self.cache.iter().for_each(|c| c.set(0));
    }

    pub(crate) fn skip(&self, node: &NodeR<'_>) -> bool {
        self.skip_in_mode(node, self.strict, self.strict_max_chars)
    }

    /// 按指定模式（默认或严格）查询跳过结论，复用双模式 2-bit 缓存且不修改 `self.strict`。
    pub(crate) fn skip_in_mode(
        &self,
        node: &NodeR<'_>,
        strict: bool,
        strict_max_chars: usize,
    ) -> bool {
        if !node.is_element() {
            return node.is_comment();
        }
        let cell = &self.cache[node.id().index()];
        let shift = if strict { 2 } else { 0 };
        let code = match (cell.get() >> shift) & 3 {
            0 => {
                let code = self.verdict_in_mode(node, strict).code();
                cell.set(cell.get() | code << shift);
                code
            }
            code => code,
        };
        match code {
            Verdict::KEEP => false,
            Verdict::SKIP => true,
            _ => strict && self.content_chars(node) <= strict_max_chars,
        }
    }

    /// 构造期已算好的硬跳过缓存（`visible[id].tags == 0` 等价于 `is_hard_skip`），O(1) 免重扫 `is_hidden`。
    #[inline]
    pub(crate) fn is_hard_skipped_cached(&self, node: &NodeR<'_>) -> bool {
        self.only_main
            && self.relaxed != Relax::Hidden
            && self
                .visible
                .get(node.id().index())
                .is_some_and(|v| v.tags == 0)
    }

    /// 硬跳过判断（脚本、样式、不可见元素、非文字按钮；不含软跳过规则），供 DOM 掩码渲染复用。
    pub(crate) fn is_hard_skip_node(&self, node: &NodeR<'_>) -> bool {
        if node.is_comment() {
            return true;
        }
        let Some(el) = element(node) else {
            return false;
        };
        if self.only_main && self.relaxed != Relax::Hidden {
            if self
                .visible
                .get(node.id().index())
                .is_some_and(|v| v.tags == 0)
            {
                return true;
            }
        } else {
            if is_non_content_tag(el.tag()) && !is_text_button(node) {
                return true;
            }
            if is_hidden(node) && self.relaxed != Relax::Hidden {
                return true;
            }
        }
        if self.only_main && crate::classes::is_visually_hidden(el) {
            return true;
        }
        el.tag() == Tag::A && is_skip_link(node, el)
    }

    /// 供 `skip_in_mode` 计算严格模式允许删减的块字符上限。
    pub(crate) fn strict_limit_for(root_chars: usize) -> usize {
        (root_chars as f64 * STRICT_MAX_SHARE) as usize
    }

    /// 文章模式下块小到可以按"文章杂项"删掉：非链接文字不超过当前主体的上限。
    fn strict_small(&self, node: &NodeR<'_>) -> bool {
        let vis = self
            .visible
            .get(node.id().index())
            .copied()
            .unwrap_or_default();
        self.strict && (vis.chars.saturating_sub(vis.link_chars) as usize) <= self.strict_max_chars
    }

    /// 子树里（不含自身）有没有块级元素。
    pub(crate) fn has_block_descendant(&self, node: &NodeR<'_>) -> bool {
        self.has_block[node.id().index()]
    }

    /// 跳过这个元素的原因；不跳过时为 `None`。诊断时用它解释每个被删掉的块（平时的判断走
    /// [`Self::skip`] 的缓存，不需要原因字符串）。
    #[allow(dead_code)]
    pub(crate) fn reason(&self, node: &NodeR<'_>) -> Option<&'static str> {
        match self.verdict_in_mode(node, self.strict) {
            Verdict::Keep => None,
            Verdict::Skip(why) => Some(why),
            Verdict::IfSmall(why) => self.strict_small(node).then_some(why),
        }
    }

    /// 跳过判断，和文章主体的大小上限无关：最后一条"文章杂项"规则只给出 [`Verdict::IfSmall`]，
    /// 由调用方按当前上限比较。
    fn verdict_in_mode(&self, node: &NodeR<'_>, strict: bool) -> Verdict {
        Verdict::from(self.verdict_inner(node, strict))
    }

    fn verdict_inner(
        &self,
        node: &NodeR<'_>,
        strict: bool,
    ) -> Result<Option<&'static str>, &'static str> {
        let Some(el) = element(node) else {
            return Ok(None);
        };
        let tag = el.tag();
        if self.only_main && self.relaxed != Relax::Hidden {
            // `compute` 构造期已对每个元素算好 `is_hard_skip` 并编码为 `visible[id].tags == 0`，
            // 直接 O(1) 复用，避免热路径对每个元素重复遍历属性检查 `is_hidden`。
            if self
                .visible
                .get(node.id().index())
                .is_some_and(|v| v.tags == 0)
            {
                return Ok(Some("hard skip"));
            }
        } else {
            if is_non_content_tag(tag) && !is_text_button(node) {
                return Ok(Some("non-content tag"));
            }
            if is_hidden(node) && self.relaxed != Relax::Hidden {
                return Ok(Some("hidden"));
            }
            if !self.only_main {
                return Ok(None);
            }
        }
        let (mut class_attr, mut id_attr, mut role_attr) = (None, None, None);
        if el.has_attrs() {
            for (name, value) in el.attrs() {
                match name {
                    "class" => {
                        class_attr.get_or_insert(value);
                    }
                    "id" => {
                        id_attr.get_or_insert(value);
                    }
                    "role" => {
                        role_attr.get_or_insert(value);
                    }
                    _ => {}
                }
            }
        }
        if class_attr.is_some_and(crate::classes::is_visually_hidden_class) {
            return Ok(Some("visually hidden"));
        }
        if matches!(tag, Tag::Nav | Tag::Aside | Tag::Footer) && !self.landmark_is_content(node) {
            return Ok(Some("nav/aside/footer"));
        }
        // 署名区是正文：作者行通常是纯链接，不能当链接墙剪掉。放在导航/侧栏/页脚判断之后：
        // 侧栏里的"本站作者"列表、页脚的作者框照常剪。
        if (class_attr.is_some() || id_attr.is_some())
            && crate::classes::is_author_list_attrs(class_attr, id_attr)
        {
            return Ok(None);
        }
        if tag == Tag::A {
            return Ok(is_skip_link(node, el).then_some("skip link"));
        }
        // An embedded quotation is editorial content. Only protect compact
        // wrappers consisting of a quote and its loader, never a recommendation
        // container that merely happens to contain a quote somewhere below it.
        if matches!(tag, Tag::Div | Tag::Section)
            && class_attr.is_some_and(|s| crate::classes::contains_ascii_ci(s, "embed"))
            && node.children().any(|n| n.tag() == Some(Tag::Blockquote))
            && node.children().all(|n| {
                n.is_comment()
                    || n.as_text().is_some_and(|t| t.trim().is_empty())
                    || matches!(n.tag(), Some(Tag::Blockquote | Tag::Script))
            })
        {
            return Ok(None);
        }
        // 页面标明的正文容器（itemprop="articleBody"、article-body、post-content……）和
        // 编辑附件只在严格规则真要删这个节点时才懒求值，避免对每个正文节点跑 Aho-Corasick 和祖先检查。
        let mut protected_strict: Option<bool> = None;
        let mut is_protected_strict = || -> bool {
            *protected_strict.get_or_insert_with(|| {
                let declared_body = self.features(node) & crate::features::ANY_TIER != 0
                    || el
                        .attr("itemprop")
                        .is_some_and(|v| v.eq_ignore_ascii_case("articleBody"));
                declared_body || self.editorial_attachment(node)
            })
        };
        if strict {
            let strict_hit = if crate::editorial::recommendation_list(node) {
                Some("article: attributed recommendation list")
            } else if crate::article::is_cleaned_tag(tag) && !is_disclosure_header(node) {
                Some("article: cleaned tag")
            } else if crate::article::link_dense(node, self) {
                Some("article: link dense")
            } else if crate::article::is_strict_comment_container(
                node,
                tag,
                self.classes_with_attrs(node, tag, class_attr, id_attr),
                self.features(node),
            ) {
                Some("article: comments container")
            } else {
                None
            };
            if let Some(why) = strict_hit
                && !is_protected_strict()
            {
                return Ok(Some(why));
            }
        }
        // 页面自己标出的正文区域（`<main>`、`role="main"`）不用软规则删
        if matches!(self.relaxed, Relax::All | Relax::Hidden)
            || matches!(tag, Tag::Body | Tag::Html)
            || is_main_landmark(tag, role_attr)
        {
            return Ok(None);
        }
        let vis = self
            .visible
            .get(node.id().index())
            .copied()
            .unwrap_or_default();
        if (vis.chars as usize) >= self.protect_chars {
            return Ok(None);
        }
        if !strict
            && class_attr.is_none()
            && id_attr.is_none()
            && role_attr.is_none()
            && tag != Tag::Header
            && (vis.links as usize) < LINK_BLOCK_MIN_LINKS
        {
            return Ok(None);
        }
        let dense = (vis.links as usize) >= LINK_BLOCK_MIN_LINKS
            && vis.link_chars as f64 >= vis.chars as f64 * LINK_BLOCK_MIN_SHARE;
        // 链接文字长（整句标题）或者带图的链接列表是内容卡片，首页和列表页上要留着；
        // 文章模式里它们是指向别的文章的推荐，不是这篇文章的正文
        let link_block = dense
            && (strict
                || ((vis.link_chars as f64 / vis.links as f64) <= LINK_BLOCK_MAX_AVG_CHARS
                    && vis.img_links * 2 < vis.links));
        // <main> 里的链接列表多半是内容本身（目录页、相册、分类列表），<article> 里的是文章的
        // 标签、分类、目录，都不当菜单删。`role="main"` 常标在整页的外层容器上，只在放宽规则时
        // 才这样对待（文档首页的目录）
        let in_relaxed_main =
            |e: Element<'_>| self.relaxed == Relax::LinkBlocks && e.attr("role") == Some("main");
        // 链接密集的块不可能是正文本身，文章模式里不受大小上限限制
        if link_block
            && (!strict || !is_protected_strict())
            && (strict
                || !node.ancestors().any(|a| {
                    matches!(a.tag(), Some(Tag::Main | Tag::Article))
                        || a.as_element().is_some_and(in_relaxed_main)
                }))
        {
            Ok(Some("link block"))
        } else if self.relaxed == Relax::LinkBlocks {
            Ok(None)
        } else if tag == Tag::Header
            && !self.landmarks(node).in_content_area(node)
            && self.landmarks(node).has_nav_below(node)
        {
            Ok(Some("header with nav"))
        } else if role_attr.is_some_and(|r| SKIP_ROLES.contains(&r)) {
            Ok(Some("skip role"))
        } else if self.classes_with_attrs(node, tag, class_attr, id_attr) & (NEG | POS) == NEG {
            Ok(Some("negative class/id"))
        } else if strict
            && (self.classes_with_attrs(node, tag, class_attr, id_attr) & STRICT != 0
                || crate::article::is_furniture(node, el, self.features(node)))
            && !is_protected_strict()
        {
            // 只有这条规则看块的大小：结论交给调用方按当前上限决定
            Err("article furniture")
        } else {
            Ok(None)
        }
    }

    /// `<nav>`、`<aside>`、`<footer>` 不当页面框架的两种情况：装着全页大部分文字、链接又不多的
    /// （有的网站把整页包在 `<aside>` 里）；`<article>` 里的 `<nav>`、`<footer>`（文章目录、
    /// 署名和标签）。后者照样过软跳过规则。`<article>` 里的 `<aside>` 多是"相关文章"，仍然去掉。
    fn landmark_is_content(&self, node: &NodeR<'_>) -> bool {
        let v = self
            .visible
            .get(node.id().index())
            .copied()
            .unwrap_or_default();
        if v.chars as f64 >= self.total_chars as f64 * WRAPPER_SHARE
            && (v.link_chars as f64) < v.chars as f64 * WRAPPER_MAX_LINK_SHARE
        {
            return true;
        }
        // 正文区里的 `<aside>` 不一定都是"相关文章"：食谱的配料表、教程的提示框、文章的资料框
        // 常用 `<aside>`。名字带负面词（sidebar/related/ad……）或链接密集的照旧当框架去掉。
        if node.tag() == Some(Tag::Aside)
            && self.landmarks(node).in_content_area(node)
            && v.chars >= 20
            && (v.link_chars as f64) < v.chars as f64 * 0.5
            && node
                .as_element()
                .is_none_or(|el| self.classes(node, el) & NEG == 0)
        {
            return true;
        }
        node.tag() != Some(Tag::Aside) && node.ancestors().any(|a| a.tag() == Some(Tag::Article))
    }

    /// 元素自身的可见文字数（只算未被硬跳过的部分；只取正文时才有）。
    pub(crate) fn visible_chars(&self, node: &NodeR<'_>) -> usize {
        self.visible
            .get(node.id().index())
            .map_or(0, |v| v.chars as usize)
    }

    /// 链接统计：（有文字的链接数，其中短链接数，子树里的图片数）。
    pub(crate) fn link_stats(&self, node: &NodeR<'_>) -> (usize, usize, usize) {
        let v = self
            .visible
            .get(node.id().index())
            .copied()
            .unwrap_or_default();
        (
            v.text_links as usize,
            v.short_links as usize,
            v.images as usize,
        )
    }

    /// 可见文字数、链接文字数、链接数。诊断用。
    pub(crate) fn stats(&self, node: &NodeR<'_>) -> (usize, usize, usize) {
        let v = self
            .visible
            .get(node.id().index())
            .copied()
            .unwrap_or_default();
        (v.chars as usize, v.link_chars as usize, v.links as usize)
    }

    /// 子树可见元素标签数（CETD 分母 T_v，至少为 1）。
    pub(crate) fn visible_tags(&self, node: &NodeR<'_>) -> usize {
        self.visible
            .get(node.id().index())
            .map_or(1, |v| (v.tags as usize).max(1))
    }

    /// 缓存的 class/id 语义分类位（NEG / POS / JUMP / STRICT）。
    pub(crate) fn class_bits(&self, node: &NodeR<'_>) -> u8 {
        match node.as_element() {
            Some(el) if !self.classes.is_empty() => self.classes(node, el),
            _ => 0,
        }
    }

    /// 构造 Skipper 时已算好的全树元素先序列表。
    pub(crate) fn element_order(&self) -> &[yolowhtml_dom::NodeId] {
        &self.order
    }

    pub(crate) fn editorial_attachment(&self, node: &NodeR<'_>) -> bool {
        let cache = &self.attachments[node.id().index()];
        if cache.get() == 0 {
            cache.set(if crate::editorial::attachment(node) {
                1
            } else {
                2
            });
        }
        cache.get() == 1
    }

    pub(crate) fn only_main(&self) -> bool {
        self.only_main
    }

    pub(crate) fn set_has_math(&mut self, v: bool) {
        self.has_math = v;
    }

    pub(crate) fn has_math(&self) -> bool {
        self.has_math
    }

    pub(crate) fn relaxed(&self) -> Relax {
        self.relaxed
    }

    pub(crate) fn is_relaxed(&self) -> bool {
        self.relaxed != Relax::None
    }
}
