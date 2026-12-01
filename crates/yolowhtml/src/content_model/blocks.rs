//! DOM 原子内容块（ACU）单遍迭代 DFS 切分与自顶向下 O(1) 结构状态传播：
//! - 显式堆叠栈迭代遍历（零递归调用，免疫深层嵌套栈溢出与多参数按值拷贝）；
//! - Euler-Tour 先序精确 O(1) DOM-LCA 树边距离；
//! - 单文本节点零拷贝直通路径 + 增量链接词计数（免 `raw_text`/`raw_link` 二次拷贝与扫描）；
//! - 自顶向下 6 层祖先语义衰减与 7 层 CETD 历史（`AncState`）及 DEPTA / 1-WL 重复模板组引用（`GroupRef`）。

use yolowhtml_dom::{NodeId, Tag};

use crate::classes::{NEG, POS};
use crate::dom::{NodeR, is_non_content_tag};
use crate::extract::Skipper;
use crate::title_match::{TitleSignature, title_agrees_with};

use super::lex::{
    AnchorBloom, CharStats, analyze_block_text, count_words_only, is_cookie_or_legal_text,
    is_noise_heading_text,
};
use super::structure::{Templates, enclosing_section, is_block_boundary};

/// 超大病理/模糊输入保护上限：块数超过此上限时直接交由确定性规则链线性渲染。
pub(crate) const MAX_MODEL_BLOCKS: usize = 12_000;

/// 轻量页面上下文（免文章候选仲裁与 Outline）。
pub(crate) struct PageContext<'a> {
    pub is_declared_article: bool,
    pub has_og_article: bool,
    pub title_sig: Option<&'a TitleSignature>,
    pub raw_title: Option<&'a str>,
    pub meta_desc: Option<&'a str>,
}

/// 单个原子内容块的紧致评分摘要（供 Stage-2 层级消息传递与 Viterbi 解码复用）。
#[derive(Clone, Copy)]
pub(crate) struct ScoredBlock {
    pub owner: NodeId,
    pub words: u32,
    pub post: f32,
    pub logit: f32,
    pub link_dens: f32,
    pub anchor_overlap: f32,
    pub sec_slot: u32,
    pub lca_dist_prev: u16,
    pub flags: u16,
    /// 所属 DEPTA 重复兄弟组编号（`u16::MAX` 表示不在任何组内）。
    pub rep_gid: u16,
    /// 所属 1-WL 结构同构兄弟组编号（`u16::MAX` 表示不在任何组内）。
    pub wl_gid: u16,
}

pub(crate) const SB_TABLE: u16 = 1 << 0;
pub(crate) const SB_CODE: u16 = 1 << 1;
pub(crate) const SB_SEC_COMMENTS: u16 = 1 << 2;
pub(crate) const SB_P_TAG: u16 = 1 << 3;
pub(crate) const SB_ELLIPSIS_P: u16 = 1 << 4;
pub(crate) const SB_TITLE_HEADING: u16 = 1 << 5;
pub(crate) const SB_HEADING: u16 = 1 << 6;
pub(crate) const SB_HAS_LINK: u16 = 1 << 7;
pub(crate) const SB_CHROME_LANDMARK: u16 = 1 << 8;
pub(crate) const SB_DEFAULT_SKIP: u16 = 1 << 9;
pub(crate) const SB_IN_MAIN_ART: u16 = 1 << 10;
pub(crate) const SB_IN_COMM: u16 = 1 << 11;

pub(crate) const F_NAV: u32 = 1 << 0;
pub(crate) const F_ASIDE: u32 = 1 << 1;
pub(crate) const F_FOOTER: u32 = 1 << 2;
pub(crate) const F_HEADER: u32 = 1 << 3;
pub(crate) const F_MAIN: u32 = 1 << 4;
pub(crate) const F_ARTICLE: u32 = 1 << 5;
pub(crate) const F_FORM: u32 = 1 << 6;
pub(crate) const F_FIGURE: u32 = 1 << 7;
pub(crate) const F_TABLE: u32 = 1 << 8;
pub(crate) const F_LIST: u32 = 1 << 9;
pub(crate) const F_QUOTE: u32 = 1 << 10;
pub(crate) const F_CODE: u32 = 1 << 11;
pub(crate) const F_ROLE_CHROME: u32 = 1 << 12;
pub(crate) const F_ROLE_MAIN: u32 = 1 << 13;
pub(crate) const F_AFTER_NOISE_H: u32 = 1 << 14;
pub(crate) const F_SEC_COMMENTS: u32 = 1 << 15;

pub(crate) const DIST_WEIGHT: [f32; 7] = [
    1.0,
    1.0 / 2.0,
    1.0 / 3.0,
    1.0 / 4.0,
    1.0 / 5.0,
    1.0 / 6.0,
    0.0,
];

/// 节点近 6 层祖先语义衰减状态与近 7 层最大 CETD（DFS 自顶向下 O(1) 传播，免逐块向上爬祖先链）。
#[derive(Clone, Copy)]
pub(crate) struct AncState {
    pub d_neg: u8,
    pub d_pos: u8,
    pub d_disc: u8,
    pub d_tier: u8,
    pub d_comm: u8,
    /// `[0]` 为当前节点自身的 CTD，`[1..7]` 为向上 1..6 层非 `body`/`html` 祖先的 CTD。
    pub ctd_hist: [f32; 7],
}

impl AncState {
    fn for_body(body: NodeR<'_>, skipper: &Skipper, ctd: &[f32]) -> Self {
        let mut s = Self {
            d_neg: 6,
            d_pos: 6,
            d_disc: 6,
            d_tier: 6,
            d_comm: 6,
            ctd_hist: [0.0; 7],
        };
        for (d, a) in std::iter::once(body)
            .chain(body.ancestors())
            .take(6)
            .enumerate()
        {
            let du = d as u8;
            let cb = skipper.class_bits(&a);
            if cb & NEG != 0 && s.d_neg == 6 {
                s.d_neg = du;
            }
            if cb & POS != 0 && s.d_pos == 6 {
                s.d_pos = du;
            }
            let fb = skipper.features(&a);
            if fb & crate::features::DISCARD != 0 && s.d_disc == 6 {
                s.d_disc = du;
            }
            if fb & crate::features::ANY_TIER != 0 && s.d_tier == 6 {
                s.d_tier = du;
            }
            if fb & crate::features::COMMENTS != 0 && s.d_comm == 6 {
                s.d_comm = du;
            }
        }
        s.ctd_hist[0] = ctd[body.id().index()];
        s
    }

    #[inline]
    fn step(self, node: &NodeR<'_>, skipper: &Skipper, node_ctd: f32) -> Self {
        let cb = skipper.class_bits(node);
        let fb = skipper.features(node);
        let mut hist = [0.0f32; 7];
        hist[0] = node_ctd;
        hist[1..7].copy_from_slice(&self.ctd_hist[0..6]);
        Self {
            d_neg: if cb & NEG != 0 {
                0
            } else {
                (self.d_neg + 1).min(6)
            },
            d_pos: if cb & POS != 0 {
                0
            } else {
                (self.d_pos + 1).min(6)
            },
            d_disc: if fb & crate::features::DISCARD != 0 {
                0
            } else {
                (self.d_disc + 1).min(6)
            },
            d_tier: if fb & crate::features::ANY_TIER != 0 {
                0
            } else {
                (self.d_tier + 1).min(6)
            },
            d_comm: if fb & crate::features::COMMENTS != 0 {
                0
            } else {
                (self.d_comm + 1).min(6)
            },
            ctd_hist: hist,
        }
    }

    #[inline]
    pub(crate) fn best_ctd(&self) -> f32 {
        let mut m = self.ctd_hist[0];
        for &v in &self.ctd_hist[1..] {
            if v > m {
                m = v;
            }
        }
        m
    }
}

#[derive(Clone, Copy)]
struct GroupRef {
    gid: u32,
    lv: u8,
}

impl GroupRef {
    const NONE: Self = Self {
        gid: u32::MAX,
        lv: 0,
    };

    #[inline]
    fn step(self, node_gid: u32) -> Self {
        if node_gid != u32::MAX {
            Self {
                gid: node_gid,
                lv: 0,
            }
        } else if self.gid != u32::MAX && self.lv < 9 {
            Self {
                gid: self.gid,
                lv: self.lv + 1,
            }
        } else {
            Self::NONE
        }
    }
}

pub(crate) struct RawBlock<'a> {
    pub owner: NodeR<'a>,
    pub section: NodeR<'a>,
    pub text_bytes: u32,
    pub words: u32,
    pub link_words: u32,
    pub stop_dens: f32,
    pub avg_wlen: f32,
    pub cstats: CharStats,
    pub short_hash: Option<u64>,
    pub anchor_hits: u32,
    pub anchor_overlap: f32,
    pub ttr_64: f32,
    pub has_price_or_unit: bool,
    pub is_kv_pair: bool,
    pub title_match: bool,
    pub cookie_or_legal: bool,
    pub ellipsis_p: bool,
    pub depth: u16,
    pub lca_prev: u16,
    pub default_skip: bool,
    pub flags: u32,
    pub anc: AncState,
    pub rep_gid: u32,
    pub rep_lv: u8,
    pub wl_gid: u32,
}

#[derive(Clone, Copy, Default)]
struct WalkState {
    depth: u16,
    in_link: bool,
    def_skipped: bool,
    flags: u32,
}

fn collapse_ws_into(src: &str, dst: &mut String) {
    dst.clear();
    for (i, part) in src.split_whitespace().enumerate() {
        if i > 0 {
            dst.push(' ');
        }
        dst.push_str(part);
    }
}

struct Acc<'a> {
    owner: Option<NodeR<'a>>,
    owner_depth: u16,
    owner_anc: AncState,
    owner_rep: GroupRef,
    owner_wl: GroupRef,
    /// 单文本节点零拷贝直通切片（约 70% 块仅含 1 个文本节点，免 `raw_text` 拷贝）。
    single_text: Option<&'a str>,
    raw_text: String,
    link_words: u32,
    state: WalkState,
    norm_buf: String,
    noise_heading_active: bool,
    noise_heading_scope_depth: u16,
    last_owner: Option<(NodeId, u16)>,
    last_sec: Option<(NodeId, NodeR<'a>)>,
    sec_cap_chars: usize,
    min_depth_since_last: u16,
    overflowed: bool,
}

impl<'a> Acc<'a> {
    #[inline(always)]
    fn has_text(&self) -> bool {
        self.single_text.is_some() || !self.raw_text.is_empty()
    }

    #[inline(always)]
    fn push_space(&mut self) {
        if let Some(prev) = self.single_text.take() {
            self.raw_text.push_str(prev);
            self.raw_text.push(' ');
        } else if !self.raw_text.is_empty() {
            self.raw_text.push(' ');
        }
    }

    #[inline(always)]
    fn push_text(&mut self, t: &'a str) {
        if self.raw_text.is_empty() {
            if let Some(prev) = self.single_text.take() {
                self.raw_text.reserve(prev.len() + t.len());
                self.raw_text.push_str(prev);
                self.raw_text.push_str(t);
            } else {
                self.single_text = Some(t);
            }
        } else {
            self.raw_text.push_str(t);
        }
    }

    fn clear_buf(&mut self) {
        self.single_text = None;
        self.raw_text.clear();
        self.link_words = 0;
        self.owner = None;
    }

    fn flush(
        &mut self,
        out: &mut Vec<RawBlock<'a>>,
        body: NodeR<'a>,
        skipper: &Skipper,
        ctx: &PageContext<'a>,
        anchor: &AnchorBloom,
    ) {
        if self.overflowed {
            self.clear_buf();
            return;
        }
        let src: &str = match self.single_text {
            Some(s) => s,
            None => self.raw_text.as_str(),
        };
        let trimmed = src.trim();
        if trimmed.is_empty() {
            self.clear_buf();
            return;
        }
        let Some(owner) = self.owner.take() else {
            self.clear_buf();
            return;
        };
        if out.len() >= MAX_MODEL_BLOCKS {
            self.overflowed = true;
            self.clear_buf();
            return;
        }

        let ts = analyze_block_text(trimmed, anchor);
        if ts.text_bytes == 0 {
            self.single_text = None;
            self.raw_text.clear();
            self.link_words = 0;
            return;
        }
        let link_words = self.link_words.min(ts.words);

        let is_h = matches!(
            owner.tag(),
            Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
        );
        let need_title = ts.text_bytes >= 7
            && (is_h || (ts.words <= 30 && ts.text_bytes <= 200))
            && ctx.title_sig.is_some();
        let need_cookie = (12..=800).contains(&ts.text_bytes);
        let need_clean = is_h || need_title || need_cookie;

        let clean: &str = if need_clean {
            if trimmed.len() as u32 != ts.text_bytes {
                collapse_ws_into(trimmed, &mut self.norm_buf);
                &self.norm_buf
            } else {
                trimmed
            }
        } else {
            trimmed
        };

        // 使用 `owner_depth` 而非首文本节点 `state.depth` 维护噪声标题作用域，
        // 避免 `<h2><a><span>Related</span></a></h2>` 内联嵌套导致作用域立即失效。
        if is_h {
            if is_noise_heading_text(clean) {
                self.noise_heading_active = true;
                self.noise_heading_scope_depth = self.owner_depth.saturating_sub(1);
            } else if self.noise_heading_active
                && self.owner_depth <= self.noise_heading_scope_depth + 2
            {
                self.noise_heading_active = false;
            }
        } else if self.noise_heading_active && self.owner_depth < self.noise_heading_scope_depth {
            self.noise_heading_active = false;
        }

        let title_match = need_title
            && clean.len() >= 7
            && (is_h || (ts.words <= 30 && clean.len() <= 200))
            && ctx
                .title_sig
                .is_some_and(|sig| title_agrees_with(sig, clean));
        let cookie_or_legal = need_cookie && is_cookie_or_legal_text(clean);
        let ellipsis_p =
            owner.tag() == Some(Tag::P) && (trimmed.ends_with("...") || trimmed.ends_with('…'));

        self.single_text = None;
        self.raw_text.clear();
        self.link_words = 0;

        // Euler-Tour DFS 先序精确 O(1) DOM-LCA 树边距离
        let lca_prev = match self.last_owner {
            None => 0,
            Some((prev_id, prev_d)) => {
                if prev_id == owner.id() {
                    0
                } else {
                    let lca_d = self.min_depth_since_last.min(prev_d).min(self.owner_depth);
                    (prev_d - lca_d) + (self.owner_depth - lca_d)
                }
            }
        };
        self.last_owner = Some((owner.id(), self.owner_depth));
        self.min_depth_since_last = self.owner_depth;

        let section = match self.last_sec {
            Some((oid, sec)) if oid == owner.id() => sec,
            _ => {
                let sec = enclosing_section(owner, body.id(), self.sec_cap_chars, skipper);
                self.last_sec = Some((owner.id(), sec));
                sec
            }
        };
        let mut flags = self.state.flags;
        if self.noise_heading_active && !is_h {
            flags |= F_AFTER_NOISE_H;
        }
        let anchor_overlap = if ts.content_words > 0 {
            ts.anchor_hits as f32 / ts.content_words as f32
        } else {
            0.0
        };

        out.push(RawBlock {
            owner,
            section,
            text_bytes: ts.text_bytes,
            words: ts.words,
            link_words,
            stop_dens: ts.stops as f32 / ts.words.max(1) as f32,
            avg_wlen: ts.avg_wlen,
            cstats: ts.cstats,
            short_hash: ts.short_hash,
            anchor_hits: ts.anchor_hits,
            anchor_overlap,
            ttr_64: ts.ttr_64,
            has_price_or_unit: ts.has_price_or_unit,
            is_kv_pair: ts.is_kv_pair,
            title_match,
            cookie_or_legal,
            ellipsis_p,
            depth: self.state.depth,
            lca_prev,
            default_skip: self.state.def_skipped,
            flags,
            anc: self.owner_anc,
            rep_gid: self.owner_rep.gid,
            rep_lv: self.owner_rep.lv,
            wl_gid: self.owner_wl.gid,
        });
    }
}

/// 迭代 DFS 显式栈帧（避免 18 参数深递归拷贝与潜在栈溢出）。
struct WalkFrame<'a> {
    next_child: Option<NodeR<'a>>,
    cur_owner: NodeR<'a>,
    cur_owner_depth: u16,
    cur_anc: AncState,
    cur_owner_anc: AncState,
    cur_rep: GroupRef,
    cur_owner_rep: GroupRef,
    cur_wl: GroupRef,
    cur_owner_wl: GroupRef,
    st: WalkState,
    flush_on_exit: bool,
    parent_depth: u16,
}

/// 单遍迭代 DFS 切分 `body` 下全部原子内容块；超过 `MAX_MODEL_BLOCKS` 上限时返回 `None`。
pub(crate) fn collect_raw_blocks<'a>(
    body: NodeR<'a>,
    body_chars: usize,
    skipper: &Skipper,
    ctd: &[f32],
    templates: &Templates,
    ctx: &PageContext<'a>,
    anchor: &AnchorBloom,
) -> Option<Vec<RawBlock<'a>>> {
    let body_anc = AncState::for_body(body, skipper, ctd);
    let mut body_anc_for_desc = body_anc;
    body_anc_for_desc.ctd_hist[0] = 0.0;

    let mut raw_blocks = Vec::with_capacity(64);
    let mut acc = Acc {
        owner: None,
        owner_depth: 0,
        owner_anc: body_anc,
        owner_rep: GroupRef::NONE,
        owner_wl: GroupRef::NONE,
        single_text: None,
        raw_text: String::new(),
        link_words: 0,
        state: WalkState::default(),
        norm_buf: String::new(),
        noise_heading_active: false,
        noise_heading_scope_depth: 0,
        last_owner: None,
        last_sec: None,
        sec_cap_chars: ((body_chars.max(1) as f64) * 0.85) as usize,
        min_depth_since_last: 0,
        overflowed: false,
    };

    let mut stack: Vec<WalkFrame<'a>> = Vec::with_capacity(64);
    stack.push(WalkFrame {
        next_child: body.first_child(),
        cur_owner: body,
        cur_owner_depth: 0,
        cur_anc: body_anc_for_desc,
        cur_owner_anc: body_anc,
        cur_rep: GroupRef::NONE,
        cur_owner_rep: GroupRef::NONE,
        cur_wl: GroupRef::NONE,
        cur_owner_wl: GroupRef::NONE,
        st: WalkState::default(),
        flush_on_exit: false,
        parent_depth: 0,
    });

    while let Some(top) = stack.last_mut() {
        if acc.overflowed {
            break;
        }
        let Some(c) = top.next_child else {
            let flush_on_exit = top.flush_on_exit;
            let parent_depth = top.parent_depth;
            stack.pop();
            if flush_on_exit {
                acc.flush(&mut raw_blocks, body, skipper, ctx, anchor);
            }
            if !stack.is_empty() {
                acc.min_depth_since_last = acc.min_depth_since_last.min(parent_depth);
            }
            continue;
        };
        top.next_child = c.next_sibling();

        if let Some(t) = c.as_text() {
            if t.trim().is_empty() {
                if acc.has_text() {
                    acc.push_space();
                }
                continue;
            }
            if acc.owner.is_none() {
                acc.owner = Some(top.cur_owner);
                acc.owner_depth = top.cur_owner_depth;
                acc.owner_anc = top.cur_owner_anc;
                acc.owner_rep = top.cur_owner_rep;
                acc.owner_wl = top.cur_owner_wl;
                acc.state = top.st;
            }
            acc.push_text(t);
            if top.st.in_link {
                acc.link_words = acc.link_words.saturating_add(count_words_only(t));
            }
            continue;
        }

        let Some(el) = c.as_element() else { continue };
        let tag = el.tag();
        let block = is_block_boundary(tag);
        if skipper.visible_chars(&c) == 0 {
            if block && !is_non_content_tag(tag) && !skipper.is_hard_skipped_cached(&c) {
                acc.flush(&mut raw_blocks, body, skipper, ctx, anchor);
            } else if !block && acc.has_text() && c.first_child().is_some() {
                acc.push_space();
            }
            continue;
        }
        if is_non_content_tag(tag) {
            continue;
        }
        let (mut class_attr, mut role_attr) = (None, None);
        if el.has_attrs() {
            for (name, value) in el.attrs() {
                match name {
                    "class" => {
                        class_attr.get_or_insert(value);
                    }
                    "role" => {
                        role_attr.get_or_insert(value);
                    }
                    _ => {}
                }
            }
        }
        if class_attr.is_some_and(crate::classes::is_visually_hidden_class) {
            continue;
        }

        // 高频单文本叶行内元素直通路径（如正文段落内的 `<a>词</a>`/`<i>词</i>`/`<sup>1</sup>`）：
        // `acc.owner` 已确定且 `c` 仅有单个文本子节点时，跳过 `skip_in_mode` 与 144B `WalkFrame` 压栈。
        if !block
            && acc.owner.is_some()
            && let Some(first) = c.first_child()
            && first.next_sibling().is_none()
            && let Some(t) = first.as_text()
        {
            acc.push_text(t);
            if top.st.in_link || tag == Tag::A {
                acc.link_words = acc.link_words.saturating_add(count_words_only(t));
            }
            acc.min_depth_since_last = acc.min_depth_since_last.min(top.st.depth);
            continue;
        }

        let parent_st = top.st;
        let mut nst = parent_st;
        nst.depth = parent_st.depth.saturating_add(1);
        if !nst.def_skipped {
            nst.def_skipped = skipper.skip_in_mode(&c, false, 0);
        }
        nst.in_link |= tag == Tag::A;
        match tag {
            Tag::Nav => nst.flags |= F_NAV,
            Tag::Aside => nst.flags |= F_ASIDE,
            Tag::Footer => nst.flags |= F_FOOTER,
            Tag::Header => nst.flags |= F_HEADER,
            Tag::Main => nst.flags |= F_MAIN,
            Tag::Article => nst.flags |= F_ARTICLE,
            Tag::Form => nst.flags |= F_FORM,
            Tag::Figure | Tag::Figcaption => nst.flags |= F_FIGURE,
            Tag::Table | Tag::Td | Tag::Th => nst.flags |= F_TABLE,
            Tag::Ul | Tag::Ol => {
                nst.flags |= F_LIST;
                if skipper.is_comments(&c) {
                    nst.flags |= F_SEC_COMMENTS;
                }
            }
            Tag::Li | Tag::Dl => nst.flags |= F_LIST,
            Tag::Blockquote => nst.flags |= F_QUOTE,
            // 仅块级 `<pre>` 标记 `F_CODE`，避免段落开头的行内 `<code>x</code>` 把整段正文误标为代码块。
            Tag::Pre => nst.flags |= F_CODE,
            Tag::Section if skipper.is_comments(&c) => nst.flags |= F_SEC_COMMENTS,
            _ => {}
        }
        if let Some(r) = role_attr {
            match r {
                "navigation" | "menu" | "menubar" | "complementary" | "contentinfo" | "banner"
                | "search" | "dialog" => nst.flags |= F_ROLE_CHROME,
                "main" | "article" => nst.flags |= F_ROLE_MAIN,
                _ => {}
            }
        }
        if block {
            acc.flush(&mut raw_blocks, body, skipper, ctx, anchor);
        }

        let cur_owner = top.cur_owner;
        let cur_owner_depth = top.cur_owner_depth;
        let cur_anc = top.cur_anc;
        let cur_owner_anc = top.cur_owner_anc;
        let cur_rep = top.cur_rep;
        let cur_owner_rep = top.cur_owner_rep;
        let cur_wl = top.cur_wl;
        let cur_owner_wl = top.cur_owner_wl;

        let cid = c.id().index();
        let (
            child_anc,
            next_owner,
            next_owner_depth,
            next_owner_anc,
            child_rep,
            next_owner_rep,
            child_wl,
            next_owner_wl,
        ) = if block && tag != Tag::Br {
            let a = cur_anc.step(&c, skipper, ctd[cid]);
            let r = cur_rep.step(templates.rep_group_of[cid]);
            let w = cur_wl.step(templates.wl_group_of[cid]);
            (a, c, nst.depth, a, r, r, w, w)
        } else if skipper.has_block_descendant(&c) {
            let a = cur_anc.step(&c, skipper, ctd[cid]);
            let r = cur_rep.step(templates.rep_group_of[cid]);
            let w = cur_wl.step(templates.wl_group_of[cid]);
            (
                a,
                cur_owner,
                cur_owner_depth,
                cur_owner_anc,
                r,
                cur_owner_rep,
                w,
                cur_owner_wl,
            )
        } else {
            (
                cur_anc,
                cur_owner,
                cur_owner_depth,
                cur_owner_anc,
                cur_rep,
                cur_owner_rep,
                cur_wl,
                cur_owner_wl,
            )
        };

        stack.push(WalkFrame {
            next_child: c.first_child(),
            cur_owner: next_owner,
            cur_owner_depth: next_owner_depth,
            cur_anc: child_anc,
            cur_owner_anc: next_owner_anc,
            cur_rep: child_rep,
            cur_owner_rep: next_owner_rep,
            cur_wl: child_wl,
            cur_owner_wl: next_owner_wl,
            st: nst,
            flush_on_exit: block,
            parent_depth: parent_st.depth,
        });
    }

    acc.flush(&mut raw_blocks, body, skipper, ctx, anchor);
    (!acc.overflowed).then_some(raw_blocks)
}
