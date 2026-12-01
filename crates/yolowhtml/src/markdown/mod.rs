//! DOM 子树转 GFM。分两层：块级渲染产出段落列表，行内渲染产出单行文本。

use std::cell::Cell;

use url::Url;
use yolowhtml_dom::{Element, Tag};

use crate::dom::{NodeR, collapse_whitespace, collapse_whitespace_into, element, raw_text, tag};
use crate::extract::Skipper;
use crate::math::{self, Math};

mod block;
mod escape;
mod inline;

use escape::*;
use inline::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Para,
    List,
    Other,
}

struct Block {
    kind: Kind,
    text: String,
}

pub(crate) struct Renderer<'a> {
    pub base: Option<&'a Url>,
    pub skipper: &'a Skipper,
    pub whitelist: Whitelist,
    pub mask: Option<&'a crate::content_model::NodeMask>,
    pub keep_data_images: bool,
    /// 扁平模式：处于表格单元格或排版表内部。此时 `table` 不再展开成子表，
    /// 内层表格只按普通容器把文字透传上来，避免嵌套表格被逐层重复渲染。
    flat: bool,
    /// 当前所在的列表、引用的层数。超过 [`MAX_NEST`] 后不再继续缩进或加 `>`。
    nest: Cell<usize>,
    /// 当前处于 `<figure>` 子树深度（用于保留被 `div` 包裹的图片与行内公式）。
    figure_depth: Cell<usize>,
    /// 当前处于 `<figcaption>` 子树深度（图注内允许 `div` 包裹的说明文本）。
    figcaption_depth: Cell<usize>,
    /// 当前处于掩码原子保留单元（`KEEP_WHOLE`：数据表、代码块、图注、公式等）深度。
    whole_depth: Cell<usize>,
}

/// 列表、引用缩进的最深层数。每层都把子树的每一行再缩进一次，几百层嵌套（解析器的栈深上限
/// 是 512）配上大量行时输出按层数成倍膨胀（模糊测试找到：32 万字节输入渲染 23 秒）。
/// 真实页面的有效嵌套远不到这么深，更深的内容照常输出，只是不再缩进。
const MAX_NEST: usize = 16;

/// 只输出哪些元素里的文字（照 trafilatura 的 TAG_CATALOG）。文章模式里，散落在 `div`、`span`、
/// `section` 里的行内文字（署名、日期、图注、按钮、"阅读更多"）不是正文段落。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whitelist {
    /// 所有容器的文字都输出（默认）。
    Off,
    /// 只输出段落、标题、列表项、引用、代码、表格单元格里的文字；`div` 为真时
    /// 只装文字的 `div` 也算段落（页面不用 `<p>` 排版时）。
    On { div: bool },
}

impl<'a> Renderer<'a> {
    pub(crate) fn new(base: Option<&'a Url>, skipper: &'a Skipper) -> Self {
        Self {
            base,
            skipper,
            whitelist: Whitelist::Off,
            mask: None,
            keep_data_images: false,
            flat: false,
            nest: Cell::new(0),
            figure_depth: Cell::new(0),
            figcaption_depth: Cell::new(0),
            whole_depth: Cell::new(0),
        }
    }

    /// 进入扁平模式：内层表格不再渲染成子表，只透传文字。
    fn as_flat(&self) -> Self {
        Self {
            base: self.base,
            skipper: self.skipper,
            whitelist: self.whitelist,
            mask: self.mask,
            keep_data_images: self.keep_data_images,
            flat: true,
            nest: Cell::new(self.nest.get()),
            figure_depth: Cell::new(self.figure_depth.get()),
            figcaption_depth: Cell::new(self.figcaption_depth.get()),
            whole_depth: Cell::new(self.whole_depth.get()),
        }
    }

    /// 在多一层列表或引用里渲染；返回值的第二项表示这一层还要不要缩进。
    fn nested<T>(&self, f: impl FnOnce() -> T) -> (T, bool) {
        let depth = self.nest.get();
        self.nest.set(depth + 1);
        let r = f();
        self.nest.set(depth);
        (r, depth < MAX_NEST)
    }

    fn with_depth<T>(cell: &Cell<usize>, f: impl FnOnce() -> T) -> T {
        let depth = cell.get();
        cell.set(depth + 1);
        let r = f();
        cell.set(depth);
        r
    }

    pub(super) fn in_figure(&self) -> bool {
        self.figure_depth.get() > 0
    }

    pub(super) fn in_figcaption(&self) -> bool {
        self.figcaption_depth.get() > 0
    }

    pub(super) fn in_whole(&self) -> bool {
        self.whole_depth.get() > 0
    }

    pub(crate) fn whitelist(mut self, w: Whitelist) -> Self {
        self.whitelist = w;
        self
    }

    pub(crate) fn mask(mut self, mask: &'a crate::content_model::NodeMask) -> Self {
        self.mask = Some(mask);
        self
    }

    pub(crate) fn keep_data_images(mut self, keep: bool) -> Self {
        self.keep_data_images = keep;
        self
    }

    /// `node` 里直接写的行内文字能不能成为一个段落。
    fn paragraph_allowed(&self, node: &NodeR<'_>) -> bool {
        if let Some(mask) = self.mask {
            return self.in_whole() || mask.keep_own(node);
        }
        allows_paragraph(node, self.skipper, self.whitelist, self.in_figcaption())
    }
}

/// 白名单模式下，`node` 里的直接行内内容是否允许渲染为段落（和 `article::prose` 共用同一口径）。
pub(crate) fn allows_paragraph(
    node: &NodeR<'_>,
    skipper: &Skipper,
    whitelist: Whitelist,
    in_figcaption: bool,
) -> bool {
    match whitelist {
        Whitelist::Off => true,
        Whitelist::On { .. } if skipper.editorial_attachment(node) => true,
        Whitelist::On { div } => match node.tag() {
            Some(
                Tag::P
                | Tag::Blockquote
                | Tag::Li
                | Tag::Dd
                | Tag::Dt
                | Tag::Td
                | Tag::Th
                // 表格标题（HTML 标准 §4.9.2）和单元格一样是表格内容
                | Tag::Caption
                | Tag::Pre
                | Tag::Code
                | Tag::Figure
                | Tag::Figcaption,
            ) => true,
            Some(Tag::Div) => div || in_figcaption || crate::dom::is_heading(node),
            // 非 `<p>` 排版的老文章（用 `<br><br>` 分段）常把正文直接放在块化 `<span>`/`<article>`/
            // `<section>`/`<main>`/`<center>` 内；`div == true` 时与 `<div>` 同口径放行，避免误丢全文。
            Some(Tag::Span | Tag::Article | Tag::Section | Tag::Main | Tag::Center) => {
                div || in_figcaption
            }
            Some(Tag::Button) => crate::extract::is_disclosure_header(node),
            _ => false,
        },
    }
}

/// 供 `article::prose` 使用的容器放行判断（包含渲染器总是保留的小标题标签 `h1`–`h6`）。
pub(crate) fn allows_prose_container(
    node: &NodeR<'_>,
    skipper: &Skipper,
    whitelist: Whitelist,
    in_figcaption: bool,
) -> bool {
    matches!(
        node.tag(),
        Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
    ) || allows_paragraph(node, skipper, whitelist, in_figcaption)
}

pub(crate) fn is_block_tag(tag: Tag) -> bool {
    use Tag::*;
    matches!(
        tag,
        Address
            | Article
            | Aside
            | Blockquote
            | Center
            | Details
            | Dd
            | Dialog
            | Div
            | Dl
            | Dt
            | Fieldset
            | Figcaption
            | Figure
            | Footer
            | Form
            | H1
            | H2
            | H3
            | H4
            | H5
            | H6
            | Header
            | Hgroup
            | Hr
            | Li
            | Main
            | Nav
            | Ol
            | P
            | Pre
            | Section
            | Summary
            | Table
            | Tbody
            | Td
            | Tfoot
            | Th
            | Thead
            | Tr
            | Ul
            | Menu
            | Dir
            | Body
            | Html
    )
}

fn is_inline_tag(tag: Tag) -> bool {
    use Tag::*;
    matches!(
        tag,
        A | Abbr
            | B
            | Bdi
            | Bdo
            | Br
            | Cite
            | Code
            | Data
            | Del
            | Dfn
            | Em
            | I
            | Img
            | Ins
            | Kbd
            | Label
            | Mark
            | Q
            | S
            | Samp
            | Small
            | Span
            | Strike
            | Strong
            | Sub
            | Sup
            | Time
            | Tt
            | U
            | Var
            | Wbr
            | Font
            | Picture
    )
}

impl Renderer<'_> {
    pub(crate) fn render(&self, roots: &[NodeR<'_>]) -> String {
        let mut blocks = Vec::new();
        for root in roots {
            if root.is_element() && self.acts_as_block(root) {
                self.block(*root, &mut blocks);
            } else {
                self.blocks_into(*root, &mut blocks);
            }
        }
        if self.skipper.only_main() {
            trim_leading_chrome(&mut blocks);
        }
        let mut out = join_blocks(&blocks);
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }

    /// 公式节点（页面里不可能有公式时直接跳过检查）。
    fn math(&self, node: &NodeR<'_>) -> Option<Math> {
        if self.skipper.has_math() {
            math::math_of(node)
        } else {
            None
        }
    }

    fn skip(&self, node: &NodeR<'_>) -> bool {
        if node.is_comment() {
            return true;
        }
        if !node.is_element() {
            return false;
        }
        if let Some(mask) = self.mask {
            if self.math(node).is_some() {
                return !self.in_whole() && self.acts_as_block(node) && !mask.visit(node);
            }
            if self.skipper.is_hard_skipped_cached(node) {
                return true;
            }
            if !self.in_whole() && self.acts_as_block(node) && !mask.visit(node) {
                return true;
            }
            if self.skipper.is_hard_skip_node(node) {
                return true;
            }
            if self.in_whole() {
                // `<figure>` 原子区域内仍过滤非披露按钮与严格噪声子节点（如 `.playlist`）
                if self.in_figure() {
                    if node.tag() == Some(Tag::Button)
                        && !crate::extract::is_disclosure_header(node)
                    {
                        return true;
                    }
                    if !mask.visit(node) && self.skipper.skip_in_mode(node, true, usize::MAX) {
                        return true;
                    }
                }
                // 标题/段落内的行内编辑链接（如 Wikipedia 的 `<span class="mw-editsection">[edit]</span>`）照常过滤
                if !self.acts_as_block(node)
                    && !mask.visit(node)
                    && self.skipper.skip_in_mode(node, false, 0)
                {
                    return true;
                }
                return false;
            }
            if self.acts_as_block(node) {
                return false;
            }
            return !mask.visit(node) && self.skipper.skip_in_mode(node, false, 0);
        }
        // 公式在 `<math>`、`<script>`、隐藏的 span 里，照常的跳过规则会把它删掉
        self.skipper.skip(node) && self.math(node).is_none()
    }

    /// 元素按块处理还是按行内处理。未知元素（自定义元素等）看里面有没有块级内容。
    fn acts_as_block(&self, node: &NodeR<'_>) -> bool {
        match self.math(node) {
            Some(Math::Tex(_, display)) => return display,
            Some(Math::Skip) => return false,
            None => {}
        }
        match node.tag() {
            Some(t) if is_block_tag(t) => true,
            // 手风琴的标题按钮自成一段（它是下面内容的小标题）
            Some(Tag::Button) if crate::extract::is_disclosure_header(node) => true,
            Some(t) if is_inline_tag(t) => self.skipper.has_block_descendant(node),
            Some(_) => self.skipper.has_block_descendant(node),
            None => false,
        }
    }
}

fn join_blocks(blocks: &[Block]) -> String {
    if blocks.is_empty() {
        return String::new();
    }
    let cap: usize =
        blocks.iter().map(|b| b.text.len()).sum::<usize>() + (blocks.len() - 1) * 2 + 1;
    let mut out = String::with_capacity(cap);
    for (i, b) in blocks.iter().enumerate() {
        if i > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&b.text);
    }
    out
}

/// 正文一级标题之前的站点框架：logo、站点名链接、"前往官网"、搜索框提示这类块，
/// 常常既不在 `<header>` 也不在 `<nav>` 里，跳过规则抓不到。只取正文时，如果前十几个块里有
/// 一级标题，就去掉它前面"像框架"的块（纯链接、纯图片、或很短又不成句）；标题块和成句的段落保留。
/// 评测集上噪声泄漏降 12%，召回基本不变。
fn trim_leading_chrome(blocks: &mut Vec<Block>) {
    let Some(h1) = blocks
        .iter()
        .take(12)
        .position(|b| b.text.starts_with("# "))
    else {
        return;
    };
    let mut i = 0;
    blocks.retain(|b| {
        let keep = i >= h1 || !looks_like_chrome(&b.text);
        i += 1;
        keep
    });
}

fn looks_like_chrome(text: &str) -> bool {
    // 标题是内容的组织结构，不当框架删
    if text.starts_with('#') {
        return false;
    }
    let plain = strip_links(&strip_images(text));
    let words = plain.split_whitespace().count();
    if words == 0 {
        return true;
    }
    let sentence = plain.contains(['.', '。', '!', '?', '！', '？']);
    !sentence && (words <= 4 || plain.chars().count() < 40)
}

/// 去掉 `![alt](src)` 图片。
fn strip_images(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("![") {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        rest = after.find(')').map_or("", |j| &after[j + 1..]);
    }
    out.push_str(rest);
    out
}

/// 去掉 `[text](href)` 链接（连同链接文字），纯链接的块因此变空。
fn strip_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find('[') {
        out.push_str(&rest[..i]);
        let after = &rest[i..];
        match (after.find("]("), after.find(')')) {
            (Some(_), Some(j)) => rest = &after[j + 1..],
            _ => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}
