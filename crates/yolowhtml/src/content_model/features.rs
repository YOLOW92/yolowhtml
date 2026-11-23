//! DOM 原子内容块（ACU）切分、86 维纯 DOM 特征栈上组装与就地对称树推理。
//!
//! 零文章仲裁依赖、零 `feat` 堆缓冲（128 对齐栈上组装并立即无界检查评分）、
//! 单遍 ASCII 快速路径词法统计、复用 Skipper 构造期可见字符与硬跳过缓存、11 维零 `ln_1p` 阈值。

use yolowhtml_dom::{Html, NodeId, Tag};

use crate::classes::{NEG, POS};
use crate::dom::{NodeR, is_non_content_tag};
use crate::extract::Skipper;
use crate::title_match::{TitleSignature, title_agrees_with};

use super::decode::{FEAT_STRIDE, predict_posterior};
use super::lex::{
    CharStats, analyze_block_text, count_words_only, is_cookie_or_legal_text, is_noise_heading_text,
};
use super::structure::{
    build_repeats, compute_page_densities, enclosing_section, is_block_boundary, tree_lca_distance,
};

/// 86 维纯 DOM 领域不变特征（与 `weights.rs` 一一对应）。
pub(crate) const NUM_FEATURES: usize = 86;

/// 超大病理/模糊输入保护上限：块数超过此上限时直接交由确定性规则链线性渲染。
pub(crate) const MAX_MODEL_BLOCKS: usize = 12_000;

/// 单个原子内容块的紧致评分摘要（仅 24 字节，避免每块搬运特征数组，且复用 `logit` 免 Viterbi `ln`）。
#[derive(Clone, Copy)]
pub(crate) struct ScoredBlock {
    pub owner: NodeId,
    pub words: u32,
    pub post: f32,
    pub logit: f32,
    pub lca_dist_prev: u16,
    pub flags: u16,
    /// 所属重复兄弟组编号（`u16::MAX` 表示不在任何重复兄弟组内）。
    pub rep_gid: u16,
}

pub(crate) const SB_TABLE: u16 = 1 << 0;
pub(crate) const SB_CODE: u16 = 1 << 1;
pub(crate) const SB_SEC_COMMENTS: u16 = 1 << 2;
pub(crate) const SB_P_TAG: u16 = 1 << 3;
pub(crate) const SB_ELLIPSIS_P: u16 = 1 << 4;
pub(crate) const SB_TITLE_HEADING: u16 = 1 << 5;
pub(crate) const SB_HEADING: u16 = 1 << 6;
pub(crate) const SB_HAS_LINK: u16 = 1 << 7;

/// 轻量页面上下文（免文章候选仲裁与 Outline）。
pub(crate) struct PageContext<'a> {
    pub is_declared_article: bool,
    pub has_og_article: bool,
    pub title_sig: Option<&'a TitleSignature>,
}

struct RawBlock<'a> {
    owner: NodeR<'a>,
    section: NodeR<'a>,
    text_bytes: u32,
    words: u32,
    link_words: u32,
    stop_dens: f32,
    avg_wlen: f32,
    cstats: CharStats,
    short_hash: Option<u64>,
    title_match: bool,
    cookie_or_legal: bool,
    ellipsis_p: bool,
    depth: u16,
    default_skip: bool,
    flags: u32,
}

const F_NAV: u32 = 1 << 0;
const F_ASIDE: u32 = 1 << 1;
const F_FOOTER: u32 = 1 << 2;
const F_HEADER: u32 = 1 << 3;
const F_MAIN: u32 = 1 << 4;
const F_ARTICLE: u32 = 1 << 5;
const F_FORM: u32 = 1 << 6;
const F_FIGURE: u32 = 1 << 7;
const F_TABLE: u32 = 1 << 8;
const F_LIST: u32 = 1 << 9;
const F_QUOTE: u32 = 1 << 10;
const F_CODE: u32 = 1 << 11;
const F_ROLE_CHROME: u32 = 1 << 12;
const F_ROLE_MAIN: u32 = 1 << 13;
const F_AFTER_NOISE_H: u32 = 1 << 14;
const F_SEC_COMMENTS: u32 = 1 << 15;

#[inline]
fn flag(bits: u32, mask: u32) -> f32 {
    f32::from(bits & mask != 0)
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

/// 切分文档为原子内容块、栈上组装 86 维纯 DOM 特征并就地用对称树打分；块数超限时提前返回空 `Vec`。
pub(crate) fn extract_and_score_blocks<'a>(
    dom: &'a Html<'a>,
    skipper: &Skipper,
    ctx: &PageContext<'a>,
) -> Vec<ScoredBlock> {
    let body = dom.body();
    let n_nodes = dom.len();
    let (body_chars, body_link_chars, _) = skipper.stats(&body);
    if body_chars == 0 {
        return Vec::new();
    }
    let body_lc_ratio = body_link_chars as f32 / body_chars as f32;

    // 1. 全页 CETD 复合密度与聚合标量（纯行内叶上界剪枝）
    let dens = compute_page_densities(dom, skipper, body_lc_ratio);

    // 2. DEPTA / MDR 宽松重复兄弟组（3 指针预滤 + 零 HashMap 栈内排序）
    let repeats = build_repeats(dom, skipper);

    #[derive(Clone, Copy, Default)]
    struct WalkState {
        depth: u16,
        in_link: bool,
        def_skipped: bool,
        flags: u32,
    }

    struct Acc<'a> {
        owner: Option<NodeR<'a>>,
        raw_text: String,
        raw_link: String,
        norm_buf: String,
        state: WalkState,
        noise_heading_active: bool,
        noise_heading_scope_depth: u16,
        overflowed: bool,
    }

    impl<'a> Acc<'a> {
        fn flush(
            &mut self,
            out: &mut Vec<RawBlock<'a>>,
            body: NodeR<'a>,
            skipper: &Skipper,
            ctx: &PageContext<'a>,
        ) {
            if self.overflowed {
                self.raw_text.clear();
                self.raw_link.clear();
                self.owner = None;
                return;
            }
            let trimmed = self.raw_text.trim();
            if trimmed.is_empty() {
                self.raw_text.clear();
                self.raw_link.clear();
                self.owner = None;
                return;
            }
            let Some(owner) = self.owner.take() else {
                self.raw_text.clear();
                self.raw_link.clear();
                return;
            };
            if out.len() >= MAX_MODEL_BLOCKS {
                self.overflowed = true;
                self.raw_text.clear();
                self.raw_link.clear();
                return;
            }

            let ts = analyze_block_text(trimmed);
            if ts.text_bytes == 0 {
                self.raw_text.clear();
                self.raw_link.clear();
                return;
            }
            let link_words = if self.raw_link.is_empty() {
                0
            } else {
                count_words_only(&self.raw_link).min(ts.words)
            };

            let need_norm = trimmed.len() as u32 != ts.text_bytes;
            let clean: &str = if need_norm {
                collapse_ws_into(trimmed, &mut self.norm_buf);
                &self.norm_buf
            } else {
                trimmed
            };

            let is_h = matches!(
                owner.tag(),
                Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
            );
            if is_h {
                if is_noise_heading_text(clean) {
                    self.noise_heading_active = true;
                    self.noise_heading_scope_depth = self.state.depth.saturating_sub(1);
                } else if self.noise_heading_active
                    && self.state.depth <= self.noise_heading_scope_depth + 2
                {
                    self.noise_heading_active = false;
                }
            } else if self.noise_heading_active && self.state.depth < self.noise_heading_scope_depth
            {
                self.noise_heading_active = false;
            }

            let title_match = clean.len() >= 7
                && (is_h || (ts.words <= 30 && clean.len() <= 200))
                && ctx
                    .title_sig
                    .is_some_and(|sig| title_agrees_with(sig, clean));
            let cookie_or_legal = is_cookie_or_legal_text(clean);
            let ellipsis_p =
                owner.tag() == Some(Tag::P) && (clean.ends_with("...") || clean.ends_with('…'));

            self.raw_text.clear();
            self.raw_link.clear();

            let section = enclosing_section(owner, body, skipper);
            let mut flags = self.state.flags;
            if self.noise_heading_active && !is_h {
                flags |= F_AFTER_NOISE_H;
            }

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
                title_match,
                cookie_or_legal,
                ellipsis_p,
                depth: self.state.depth,
                default_skip: self.state.def_skipped,
                flags,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_blocks<'a>(
        node: NodeR<'a>,
        cur_owner: NodeR<'a>,
        st: WalkState,
        acc: &mut Acc<'a>,
        out: &mut Vec<RawBlock<'a>>,
        body: NodeR<'a>,
        skipper: &Skipper,
        ctx: &PageContext<'a>,
    ) {
        if acc.overflowed {
            return;
        }
        for c in node.children() {
            if acc.overflowed {
                return;
            }
            if let Some(t) = c.as_text() {
                if t.trim().is_empty() {
                    if !acc.raw_text.is_empty() {
                        acc.raw_text.push(' ');
                    }
                    continue;
                }
                if acc.owner.is_none() {
                    acc.owner = Some(cur_owner);
                    acc.state = st;
                }
                acc.raw_text.push_str(t);
                if st.in_link {
                    acc.raw_link.push_str(t);
                    acc.raw_link.push(' ');
                }
                continue;
            }
            let Some(el) = c.as_element() else { continue };
            let tag = el.tag();
            let block = is_block_boundary(tag);
            // O(1) 复用 Skipper 可见字符数：空容器、<img>/<br>/<hr>、惰性/硬跳过子树直接剪枝
            if skipper.visible_chars(&c) == 0 {
                if block && !is_non_content_tag(tag) && !skipper.is_hard_skipped_cached(&c) {
                    acc.flush(out, body, skipper, ctx);
                } else if !block && !acc.raw_text.is_empty() && c.first_child().is_some() {
                    acc.raw_text.push(' ');
                }
                continue;
            }
            if is_non_content_tag(tag) {
                continue;
            }
            let (mut class_attr, mut role_attr) = (None, None);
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
            if class_attr.is_some_and(crate::classes::is_visually_hidden_class) {
                continue;
            }
            let mut nst = st;
            nst.depth = st.depth.saturating_add(1);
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
                Tag::Ul | Tag::Ol | Tag::Li | Tag::Dl => nst.flags |= F_LIST,
                Tag::Blockquote => nst.flags |= F_QUOTE,
                Tag::Pre | Tag::Code => nst.flags |= F_CODE,
                Tag::Section if skipper.is_comments(&c) => nst.flags |= F_SEC_COMMENTS,
                _ => {}
            }
            if let Some(r) = role_attr {
                match r {
                    "navigation" | "menu" | "menubar" | "complementary" | "contentinfo"
                    | "banner" | "search" | "dialog" => nst.flags |= F_ROLE_CHROME,
                    "main" | "article" => nst.flags |= F_ROLE_MAIN,
                    _ => {}
                }
            }
            if block {
                acc.flush(out, body, skipper, ctx);
            }
            let next_owner = if block && tag != Tag::Br {
                c
            } else {
                cur_owner
            };
            walk_blocks(c, next_owner, nst, acc, out, body, skipper, ctx);
            if block {
                acc.flush(out, body, skipper, ctx);
            }
        }
    }

    let mut raw_blocks = Vec::with_capacity(64);
    let mut acc = Acc {
        owner: None,
        raw_text: String::with_capacity(256),
        raw_link: String::with_capacity(128),
        norm_buf: String::new(),
        state: WalkState::default(),
        noise_heading_active: false,
        noise_heading_scope_depth: 0,
        overflowed: false,
    };
    walk_blocks(
        body,
        body,
        WalkState::default(),
        &mut acc,
        &mut raw_blocks,
        body,
        skipper,
        ctx,
    );
    acc.flush(&mut raw_blocks, body, skipper, ctx);

    if acc.overflowed {
        return Vec::new();
    }
    let nb = raw_blocks.len();
    if nb == 0 {
        return Vec::new();
    }

    // 4. 全页统计、重复短文本排序计数、单遍融合 6 层祖先打分
    let mut dup_cnt = vec![1u32; nb];
    let mut short_pairs: Vec<(u64, u32)> = Vec::new();
    let mut neg_v = vec![0.0f32; nb];
    let mut pos_v = vec![0.0f32; nb];
    let mut anc_discard_v = vec![0.0f32; nb];
    let mut anc_tier_v = vec![0.0f32; nb];
    let mut anc_comm_v = vec![0.0f32; nb];
    let mut best_anc_ctd_v = vec![0.0f32; nb];

    let mut page_words = 0u64;
    let mut max_depth = 1u16;
    let mut first_title_h: Option<usize> = None;

    for (i, b) in raw_blocks.iter().enumerate() {
        page_words += u64::from(b.words);
        if b.depth > max_depth {
            max_depth = b.depth;
        }
        if let Some(hv) = b.short_hash {
            short_pairs.push((hv, i as u32));
        }
        if first_title_h.is_none()
            && b.title_match
            && matches!(b.owner.tag(), Some(Tag::H1 | Tag::H2 | Tag::H3))
        {
            first_title_h = Some(i);
        }
        let (mut neg, mut pos, mut disc, mut tier, mut comm) =
            (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let mut best_ctd = dens.ctd[b.owner.id().index()];
        let mut hit_body = false;
        for (d, a) in std::iter::once(b.owner)
            .chain(b.owner.ancestors())
            .take(7)
            .enumerate()
        {
            if d < 6 {
                let wd = 1.0 / (1.0 + d as f32);
                let cb = skipper.class_bits(&a);
                if cb & NEG != 0 && neg == 0.0 {
                    neg = wd;
                }
                if cb & POS != 0 && pos == 0.0 {
                    pos = wd;
                }
                let fb = skipper.features(&a);
                if fb & crate::features::DISCARD != 0 && disc == 0.0 {
                    disc = wd;
                }
                if fb & crate::features::ANY_TIER != 0 && tier == 0.0 {
                    tier = wd;
                }
                if fb & crate::features::COMMENTS != 0 && comm == 0.0 {
                    comm = wd;
                }
            }
            if d >= 1 && !hit_body {
                if matches!(a.tag(), Some(Tag::Body | Tag::Html)) {
                    hit_body = true;
                } else {
                    best_ctd = best_ctd.max(dens.ctd[a.id().index()]);
                }
            }
        }
        neg_v[i] = neg;
        pos_v[i] = pos;
        anc_discard_v[i] = disc;
        anc_tier_v[i] = tier;
        anc_comm_v[i] = comm;
        best_anc_ctd_v[i] = best_ctd;
    }

    if !short_pairs.is_empty() {
        short_pairs.sort_unstable_by_key(|&(h, _)| h);
        let mut start = 0;
        while start < short_pairs.len() {
            let h = short_pairs[start].0;
            let mut end = start + 1;
            while end < short_pairs.len() && short_pairs[end].0 == h {
                end += 1;
            }
            let cnt = (end - start) as u32;
            if cnt > 1 {
                for &(_, bi) in &short_pairs[start..end] {
                    dup_cnt[bi as usize] = cnt;
                }
            }
            start = end;
        }
    }

    let page_words_f = page_words.max(1) as f32;
    let page_mean_w = page_words_f / (nb as f32);
    let page_prose_ratio = dens.page_p_chars as f32 / (body_chars.max(1) as f32);

    // 5. Kadane O(n) 最大子序列分割（MSS, Pasternack & Roth WWW 2009）
    let mut best_sum = f32::NEG_INFINITY;
    let mut cur_sum = 0.0f32;
    let mut cur_start = 0usize;
    let mut mss_l = 0usize;
    let mut mss_r = 0usize;
    for (i, b) in raw_blocks.iter().enumerate() {
        let nl = b.words.saturating_sub(b.link_words) as f32;
        let lk = b.link_words as f32;
        let s = nl - 2.0 * lk - 3.0;
        if cur_sum <= 0.0 {
            cur_sum = s;
            cur_start = i;
        } else {
            cur_sum += s;
        }
        if cur_sum > best_sum {
            best_sum = cur_sum;
            mss_l = cur_start;
            mss_r = i;
        }
    }

    // 6. 前缀和 O(n) 多尺度 Content-Code Blurring（窗口 r=3 与 r=10）
    let mut pref_w = vec![0.0f32; nb + 1];
    let mut pref_ld = vec![0.0f32; nb + 1];
    let mut pref_sd = vec![0.0f32; nb + 1];
    let mut pref_ctd = vec![0.0f32; nb + 1];
    let inv_max_ctd = 1.0 / dens.max_ctd;
    for (i, b) in raw_blocks.iter().enumerate() {
        let w = b.words.max(1) as f32;
        pref_w[i + 1] = pref_w[i] + (b.words as f32).ln_1p();
        pref_ld[i + 1] = pref_ld[i] + (b.link_words as f32 / w);
        pref_sd[i + 1] = pref_sd[i] + b.stop_dens;
        pref_ctd[i + 1] = pref_ctd[i] + dens.ctd[b.section.id().index()] * inv_max_ctd;
    }
    let win_avg = |pref: &[f32], i: usize, r: usize| -> f32 {
        let lo = i.saturating_sub(r);
        let hi = (i + r + 1).min(nb);
        (pref[hi] - pref[lo]) / (hi - lo).max(1) as f32
    };

    // 7. 同容器聚合特征（O(1) 扁平索引数组）
    #[derive(Default, Clone, Copy)]
    struct SecAgg {
        cnt: u32,
        sum_w: f32,
        sum_sd: f32,
        sum_neg: f32,
        sum_pos: f32,
    }
    let mut sec_slot = vec![u32::MAX; n_nodes];
    let mut sec_aggs: Vec<SecAgg> = Vec::with_capacity(nb.min(64));
    for (i, b) in raw_blocks.iter().enumerate() {
        let sid = b.section.id().index();
        let slot = if sec_slot[sid] == u32::MAX {
            let s = sec_aggs.len() as u32;
            sec_slot[sid] = s;
            sec_aggs.push(SecAgg::default());
            s as usize
        } else {
            sec_slot[sid] as usize
        };
        let e = &mut sec_aggs[slot];
        e.cnt += 1;
        e.sum_w += pref_w[i + 1] - pref_w[i];
        e.sum_sd += b.stop_dens;
        e.sum_neg += neg_v[i];
        e.sum_pos += pos_v[i];
    }

    // 8. Web2Text 相邻块 DOM-LCA 距离
    let mut lca_prev = vec![0u16; nb];
    for i in 1..nb {
        lca_prev[i] = tree_lca_distance(
            raw_blocks[i - 1].owner,
            raw_blocks[i - 1].depth,
            raw_blocks[i].owner,
            raw_blocks[i].depth,
        );
    }

    // 9. 128 对齐栈上组装 86 维特征并立即调用无界检查对称树打分
    let mut out = Vec::with_capacity(nb);
    let mut feat = [0.0f32; FEAT_STRIDE];
    let inv_body_chars = 1.0 / body_chars.max(1) as f32;
    let inv_max_td = 1.0 / dens.max_td;
    let inv_max_ntd = 1.0 / dens.max_ntd;
    let inv_max_depth = 1.0 / f32::from(max_depth);
    let inv_nb_denom = 1.0 / nb.saturating_sub(1).max(1) as f32;
    let inv_nb = 1.0 / nb as f32;
    let inv_page_words = 1.0 / page_words_f;
    let inv_page_mean_w = 1.0 / page_mean_w.max(1.0);
    let top_art_f = dens.top_art_count as f32;

    for (i, b) in raw_blocks.iter().enumerate() {
        let w = b.words;
        let w1 = w.max(1) as f32;
        let lw = b.link_words;
        let nlw = w.saturating_sub(lw);
        let link_dens = (lw as f32 / w1).min(1.0);
        let lines = (b.text_bytes as usize).div_ceil(80).max(1) as f32;
        let wrapped_td = w as f32 / lines;

        let p2_idx = b.section.id().index();
        let (own_c, _, _) = skipper.stats(&b.owner);
        let own_td = own_c as f32 / skipper.visible_tags(&b.owner) as f32;
        let (sec_c, sec_lc, _) = skipper.stats(&b.section);
        let sec_t = skipper.visible_tags(&b.section);
        let sec_td = sec_c as f32 / sec_t as f32;
        let sec_ntd = sec_c.saturating_sub(sec_lc) as f32 / sec_t as f32;

        let tag = b.owner.tag();
        let is_heading = matches!(
            tag,
            Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
        );
        let rel_pos = i as f32 * inv_nb_denom;
        let (before_h1, dist_h1) = match first_title_h {
            Some(h) => (f32::from(i < h), (i as f32 - h as f32) * inv_nb),
            None => (0.0, rel_pos),
        };

        let (rep, rep_gid) = match repeats.nearest(&b.owner) {
            Some((g, lv, gid)) => (
                [
                    g.items as f32,
                    lv as f32,
                    g.total_chars as f32 / g.items.max(1) as f32,
                    g.link_chars as f32 / g.total_chars.max(1) as f32,
                    g.total_chars as f32 * inv_body_chars,
                    g.with_image as f32 / g.items.max(1) as f32,
                    g.len_cv,
                    f32::from(g.is_article),
                ],
                u16::try_from(gid).unwrap_or(u16::MAX),
            ),
            None => ([0.0; 8], u16::MAX),
        };

        let in_mss = f32::from(i >= mss_l && i <= mss_r && best_sum > 0.0);
        let mss_dist = if i < mss_l {
            -((mss_l - i) as f32) * inv_nb
        } else if i > mss_r {
            ((i - mss_r) as f32) * inv_nb
        } else {
            0.0
        };
        let lca_p = f32::from(lca_prev[i]);
        let lca_n = if i + 1 < nb {
            f32::from(lca_prev[i + 1])
        } else {
            0.0
        };
        let sa = sec_aggs[sec_slot[p2_idx] as usize];
        let sc = sa.cnt.max(1) as f32;
        let inv_sc = 1.0 / sc;

        feat[..NUM_FEATURES].copy_from_slice(&[
            // Group A: Boilerpipe shallow text (0..7)
            w as f32,
            link_dens,
            wrapped_td,
            b.avg_wlen,
            nlw as f32,
            w as f32 * inv_page_words,
            w as f32 * inv_page_mean_w,
            // Group B: jusText stopword + char-class entropy (7..16)
            b.stop_dens,
            b.cstats.punct_cnt / w1,
            b.cstats.ends_sent,
            b.cstats.starts_upper,
            b.cstats.digit_ratio,
            b.cstats.upper_ratio,
            b.cstats.sym_ratio,
            b.cstats.entropy,
            dup_cnt[i].saturating_sub(1) as f32,
            // Group C: CETD / CETR (16..24)
            own_td,
            sec_td * inv_max_td,
            sec_ntd * inv_max_ntd,
            dens.ctd[p2_idx] * inv_max_ctd,
            best_anc_ctd_v[i] * inv_max_ctd,
            sec_lc as f32 / sec_c.max(1) as f32,
            sec_c as f32 * inv_body_chars,
            sec_t as f32,
            // Group D: HTML5 semantic landmarks + tags + cached classes/features (24..49)
            flag(b.flags, F_NAV),
            flag(b.flags, F_ASIDE),
            flag(b.flags, F_FOOTER),
            flag(b.flags, F_HEADER),
            flag(b.flags, F_MAIN),
            flag(b.flags, F_ARTICLE),
            flag(b.flags, F_FORM),
            flag(b.flags, F_FIGURE),
            flag(b.flags, F_TABLE),
            flag(b.flags, F_LIST),
            flag(b.flags, F_QUOTE),
            flag(b.flags, F_CODE),
            f32::from(is_heading),
            f32::from(tag == Some(Tag::H1)),
            f32::from(tag == Some(Tag::P)),
            f32::from(tag == Some(Tag::Li)),
            f32::from(matches!(tag, Some(Tag::Td | Tag::Th))),
            f32::from(matches!(tag, Some(Tag::Div | Tag::Section))),
            neg_v[i],
            pos_v[i],
            anc_discard_v[i],
            anc_tier_v[i],
            anc_comm_v[i],
            flag(b.flags, F_ROLE_CHROME),
            flag(b.flags, F_ROLE_MAIN),
            // Group E: DOM depth + page-level structure (49..55)
            f32::from(b.depth) * inv_max_depth,
            f32::from(b.default_skip),
            f32::from(ctx.is_declared_article),
            body_lc_ratio,
            page_prose_ratio,
            top_art_f,
            // Group F: Title-anchor & section-heading geometry (55..61)
            f32::from(b.title_match),
            rel_pos,
            before_h1,
            dist_h1,
            flag(b.flags, F_AFTER_NOISE_H),
            f32::from(b.cookie_or_legal),
            // Group G: DEPTA/MDR relaxed repetitive sibling structure (61..69)
            rep[0],
            rep[1],
            rep[2],
            rep[3],
            rep[4],
            rep[5],
            rep[6],
            rep[7],
            // Group H: MSS + Web2Text LCA + Multi-scale CCB + Container agg (69..86)
            in_mss,
            mss_dist,
            lca_p,
            lca_n,
            win_avg(&pref_w, i, 3),
            win_avg(&pref_ld, i, 3),
            win_avg(&pref_sd, i, 3),
            win_avg(&pref_ctd, i, 3),
            win_avg(&pref_w, i, 10),
            win_avg(&pref_ld, i, 10),
            win_avg(&pref_sd, i, 10),
            win_avg(&pref_ctd, i, 10),
            sc,
            sa.sum_w * inv_sc,
            sa.sum_sd * inv_sc,
            sa.sum_neg * inv_sc,
            sa.sum_pos * inv_sc,
        ]);

        let mut sb_flags = 0u16;
        if b.flags & F_TABLE != 0 {
            sb_flags |= SB_TABLE;
        }
        if b.flags & F_CODE != 0 {
            sb_flags |= SB_CODE;
        }
        if b.flags & F_SEC_COMMENTS != 0 {
            sb_flags |= SB_SEC_COMMENTS;
        }
        if tag == Some(Tag::P) {
            sb_flags |= SB_P_TAG;
        }
        if b.ellipsis_p {
            sb_flags |= SB_ELLIPSIS_P;
        }
        if is_heading {
            sb_flags |= SB_HEADING;
            if b.title_match && matches!(tag, Some(Tag::H1 | Tag::H2 | Tag::H3)) {
                sb_flags |= SB_TITLE_HEADING;
            }
        }
        if lw > 0 {
            sb_flags |= SB_HAS_LINK;
        }
        let (post, logit) = predict_posterior(&feat);
        out.push(ScoredBlock {
            owner: b.owner.id(),
            words: w,
            post,
            logit,
            lca_dist_prev: lca_prev[i],
            flags: sb_flags,
            rep_gid,
        });
    }
    out
}
