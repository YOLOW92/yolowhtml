//! 122 维跨学科领域不变特征栈上组装与 AVX2 8 块并行 Stage-1 对称决策树就地打分。
//!
//! 零文章仲裁依赖、零 `feat` 堆缓冲（128 对齐栈上微批转置 + AVX2 8 块并行评分）、
//! 融合 CETD / jusText / DEPTA / 1-WL 子树同构 / Page-Anchor Bloom / Haar 小波边界对比 /
//! 主容器重复组占比与节内词法对比。

use yolowhtml_dom::{Html, Tag};

use crate::extract::Skipper;

use super::blocks::{
    DIST_WEIGHT, F_AFTER_NOISE_H, F_ARTICLE, F_ASIDE, F_CODE, F_FIGURE, F_FOOTER, F_FORM, F_HEADER,
    F_LIST, F_MAIN, F_NAV, F_QUOTE, F_ROLE_CHROME, F_ROLE_MAIN, F_SEC_COMMENTS, F_TABLE,
    collect_raw_blocks,
};
pub(crate) use super::blocks::{
    PageContext, SB_CHROME_LANDMARK, SB_CODE, SB_DEFAULT_SKIP, SB_ELLIPSIS_P, SB_HAS_LINK,
    SB_HEADING, SB_IN_COMM, SB_IN_MAIN_ART, SB_P_TAG, SB_SEC_COMMENTS, SB_TABLE, SB_TITLE_HEADING,
    ScoredBlock,
};
use super::decode::{Batch8, FEAT_STRIDE, predict_posterior, predict_posterior_batch8};
use super::lex::AnchorBloom;
use super::structure::{build_templates, compute_page_densities, fast_ln};

/// 122 维跨学科纯 DOM 领域不变特征（86 维基础 + 36 维主题锚点/1-WL同构/Haar小波/主容器组占比/节对比）。
pub(crate) const NUM_FEATURES: usize = 122;

#[inline]
fn flag(bits: u32, mask: u32) -> f32 {
    f32::from(bits & mask != 0)
}

fn count_dups(pairs: &mut [(u64, u32)], dst: &mut [u32]) {
    if pairs.len() < 2 {
        return;
    }
    pairs.sort_unstable_by_key(|&(h, _)| h);
    let mut start = 0;
    while start < pairs.len() {
        let h = pairs[start].0;
        let mut end = start + 1;
        while end < pairs.len() && pairs[end].0 == h {
            end += 1;
        }
        let cnt = (end - start) as u32;
        if cnt > 1 {
            for &(_, bi) in &pairs[start..end] {
                dst[bi as usize] = cnt;
            }
        }
        start = end;
    }
}

/// 组装全部块的 122 维特征并交给回调 `on_block(feat, scored_stub)` 消费。
fn for_each_block_features<'a>(
    dom: &'a Html<'a>,
    skipper: &Skipper,
    ctx: &PageContext<'a>,
    mut on_block: impl FnMut(&[f32; NUM_FEATURES], ScoredBlock),
) -> usize {
    let body = dom.body();
    let n_nodes = dom.len();
    let (body_chars, body_link_chars, _) = skipper.stats(&body);
    if body_chars == 0 {
        return 0;
    }
    let body_lc_ratio = body_link_chars as f32 / body_chars as f32;
    let body_nl_chars = body_chars.saturating_sub(body_link_chars).max(1) as f32;

    // 1. 全页 CETD 复合密度与聚合标量（纯行内叶上界剪枝）
    let dens = compute_page_densities(dom, skipper, body_lc_ratio);

    // 2. 单遍后序融合 DEPTA + 1-WL 子树同构模板结构表
    let templates = build_templates(dom, skipper);

    // 3. 零堆分配 256-bit 页面主题锚点 Bloom 签名（<title> + <meta description>）
    let anchor = AnchorBloom::from_texts(ctx.raw_title, ctx.meta_desc);

    let Some(raw_blocks) = collect_raw_blocks(
        body, body_chars, skipper, &dens.ctd, &templates, ctx, &anchor,
    ) else {
        return 0;
    };
    let nb = raw_blocks.len();
    if nb == 0 {
        return 0;
    }

    // 4. 全页统计、重复短文本 & 1-WL 全局模板频次排序计数
    let mut dup_cnt = vec![1u32; nb];
    let mut wl_global_cnt = vec![1u32; nb];
    let mut short_pairs: Vec<(u64, u32)> = Vec::new();
    let mut wl_pairs: Vec<(u64, u32)> = Vec::with_capacity(nb);

    let mut page_words = 0u64;
    let mut page_nl_words = 0u64;
    let mut max_depth = 1u16;
    let mut first_title_h: Option<usize> = None;

    for (i, b) in raw_blocks.iter().enumerate() {
        page_words += u64::from(b.words);
        page_nl_words += u64::from(b.words.saturating_sub(b.link_words));
        if b.depth > max_depth {
            max_depth = b.depth;
        }
        if let Some(hv) = b.short_hash {
            short_pairs.push((hv, i as u32));
        }
        let wh = templates.wl_hash[b.owner.id().index()];
        if wh != 0 {
            wl_pairs.push((wh, i as u32));
        }
        if first_title_h.is_none()
            && b.title_match
            && matches!(b.owner.tag(), Some(Tag::H1 | Tag::H2 | Tag::H3))
        {
            first_title_h = Some(i);
        }
    }
    count_dups(&mut short_pairs, &mut dup_cnt);
    count_dups(&mut wl_pairs, &mut wl_global_cnt);

    let page_words_f = page_words.max(1) as f32;
    let page_nl_words_f = page_nl_words.max(1) as f32;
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

    // 6. 前缀和 O(n)：多尺度 CCB + Haar 因果/反因果边界对比 + 锚点平滑
    let mut pref_w = vec![0.0f32; nb + 1];
    let mut pref_ld = vec![0.0f32; nb + 1];
    let mut pref_sd = vec![0.0f32; nb + 1];
    let mut pref_ctd = vec![0.0f32; nb + 1];
    let mut pref_anchor = vec![0.0f32; nb + 1];
    let inv_max_ctd = 1.0 / dens.max_ctd;
    for (i, b) in raw_blocks.iter().enumerate() {
        let w = b.words.max(1) as f32;
        pref_w[i + 1] = pref_w[i] + fast_ln(1.0 + b.words as f32);
        pref_ld[i + 1] = pref_ld[i] + (b.link_words as f32 / w);
        pref_sd[i + 1] = pref_sd[i] + b.stop_dens;
        pref_ctd[i + 1] = pref_ctd[i] + dens.ctd[b.section.id().index()] * inv_max_ctd;
        pref_anchor[i + 1] = pref_anchor[i] + b.anchor_overlap;
    }
    let win_avg = |pref: &[f32], i: usize, r: usize| -> f32 {
        let lo = i.saturating_sub(r);
        let hi = (i + r + 1).min(nb);
        (pref[hi] - pref[lo]) / (hi - lo).max(1) as f32
    };
    let haar_diff = |pref: &[f32], i: usize, r: usize| -> f32 {
        let l_lo = i.saturating_sub(r);
        let l_cnt = i - l_lo;
        let r_hi = (i + 1 + r).min(nb);
        let r_cnt = r_hi.saturating_sub(i + 1);
        if l_cnt == 0 || r_cnt == 0 {
            return 0.0;
        }
        (pref[r_hi] - pref[i + 1]) / (r_cnt as f32) - (pref[i] - pref[l_lo]) / (l_cnt as f32)
    };

    // 7. 同容器与重复模板组聚合特征（O(1) 扁平索引数组）
    #[derive(Default, Clone, Copy)]
    struct SecAgg {
        cnt: u32,
        p_cnt: u32,
        ell_p: u32,
        link_blocks: u32,
        sum_w: f32,
        sum_sd: f32,
        sum_neg: f32,
        sum_pos: f32,
        sum_comm: f32,
        sum_anchor: f32,
        sum_nlw: f32,
    }
    let mut sec_slot = vec![u32::MAX; n_nodes];
    let mut sec_aggs: Vec<SecAgg> = Vec::with_capacity(nb.min(64));
    let mut rep_anchor_sum = vec![(0.0f32, 0u32); templates.rep_groups.len()];
    let mut wl_anchor_sum = vec![(0.0f32, 0u32); templates.wl_groups.len()];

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
        if b.owner.tag() == Some(Tag::P) {
            e.p_cnt += 1;
            if b.ellipsis_p {
                e.ell_p += 1;
            }
        }
        if b.link_words * 2 > b.words {
            e.link_blocks += 1;
        }
        e.sum_w += pref_w[i + 1] - pref_w[i];
        e.sum_sd += b.stop_dens;
        e.sum_neg += DIST_WEIGHT[b.anc.d_neg as usize];
        e.sum_pos += DIST_WEIGHT[b.anc.d_pos as usize];
        e.sum_comm += DIST_WEIGHT[b.anc.d_comm as usize];
        e.sum_anchor += b.anchor_overlap;
        e.sum_nlw += b.words.saturating_sub(b.link_words) as f32;
        if b.rep_gid != u32::MAX {
            let ra = &mut rep_anchor_sum[b.rep_gid as usize];
            ra.0 += b.anchor_overlap;
            ra.1 += 1;
        }
        if b.wl_gid != u32::MAX {
            let wa = &mut wl_anchor_sum[b.wl_gid as usize];
            wa.0 += b.anchor_overlap;
            wa.1 += 1;
        }
    }

    let inv_body_chars = 1.0 / body_chars.max(1) as f32;
    let inv_body_nl_chars = 1.0 / body_nl_chars;
    let inv_max_td = 1.0 / dens.max_td;
    let inv_max_ntd = 1.0 / dens.max_ntd;
    let inv_max_depth = 1.0 / f32::from(max_depth);
    let inv_nb_denom = 1.0 / nb.saturating_sub(1).max(1) as f32;
    let inv_nb = 1.0 / nb as f32;
    let inv_page_words = 1.0 / page_words_f;
    let inv_page_nl_words = 1.0 / page_nl_words_f;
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
        let owner_idx = b.owner.id().index();
        let (own_c, _, _) = skipper.stats(&b.owner);
        let own_td = own_c as f32 / skipper.visible_tags(&b.owner) as f32;
        let (sec_c, sec_lc, _) = skipper.stats(&b.section);
        let sec_t = skipper.visible_tags(&b.section);
        let sec_td = sec_c as f32 / sec_t as f32;
        let sec_ntd = sec_c.saturating_sub(sec_lc) as f32 / sec_t as f32;
        let sec_nl_share = (sec_c.saturating_sub(sec_lc) as f32 * inv_body_nl_chars).min(1.0);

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

        let (rep, rep_gid, rep_nl_share) = if b.rep_gid != u32::MAX {
            let g = templates.rep_groups[b.rep_gid as usize];
            (
                [
                    g.items as f32,
                    f32::from(b.rep_lv),
                    g.total_chars as f32 / g.items.max(1) as f32,
                    g.link_chars as f32 / g.total_chars.max(1) as f32,
                    g.total_chars as f32 * inv_body_chars,
                    g.with_image as f32 / g.items.max(1) as f32,
                    g.len_cv,
                    f32::from(g.is_article),
                ],
                u16::try_from(b.rep_gid).unwrap_or(u16::MAX),
                (g.total_chars.saturating_sub(g.link_chars) as f32 * inv_body_nl_chars).min(1.0),
            )
        } else {
            ([0.0; 8], u16::MAX, 0.0f32)
        };

        let (wl_rep, wl_gid, wl_nl_share) = if b.wl_gid != u32::MAX {
            let g = templates.wl_groups[b.wl_gid as usize];
            (
                [
                    g.items as f32,
                    g.link_chars as f32 / g.total_chars.max(1) as f32,
                    g.total_chars as f32 * inv_body_chars,
                    g.len_cv,
                    g.with_image as f32 / g.items.max(1) as f32,
                ],
                u16::try_from(b.wl_gid).unwrap_or(u16::MAX),
                (g.total_chars.saturating_sub(g.link_chars) as f32 * inv_body_nl_chars).min(1.0),
            )
        } else {
            ([0.0; 5], u16::MAX, 0.0f32)
        };

        let group_nl_share = rep_nl_share.max(wl_nl_share);
        let group_char_share = rep[4].max(wl_rep[2]);
        let in_ma = (b.flags & (F_ARTICLE | F_MAIN | F_ROLE_MAIN)) != 0;
        let in_ma_group_signal = if in_ma {
            group_char_share
        } else {
            -group_char_share
        };

        let rep_anchor_mean = if b.rep_gid != u32::MAX {
            let (s, c) = rep_anchor_sum[b.rep_gid as usize];
            s / c.max(1) as f32
        } else if b.wl_gid != u32::MAX {
            let (s, c) = wl_anchor_sum[b.wl_gid as usize];
            s / c.max(1) as f32
        } else {
            0.0
        };

        let in_mss = f32::from(i >= mss_l && i <= mss_r && best_sum > 0.0);
        let mss_dist = if i < mss_l {
            -((mss_l - i) as f32) * inv_nb
        } else if i > mss_r {
            ((i - mss_r) as f32) * inv_nb
        } else {
            0.0
        };
        let lca_p = f32::from(b.lca_prev);
        let lca_n = if i + 1 < nb {
            f32::from(raw_blocks[i + 1].lca_prev)
        } else {
            0.0
        };
        let s_slot = sec_slot[p2_idx];
        let sa = sec_aggs[s_slot as usize];
        let sc = sa.cnt.max(1) as f32;
        let inv_sc = 1.0 / sc;

        let parent_ctd = b.anc.ctd_hist[1];
        let ctd_local_ratio = (dens.ctd[owner_idx] / (parent_ctd + 1e-3)).min(10.0);
        let prev_depth = if i > 0 {
            f32::from(raw_blocks[i - 1].depth)
        } else {
            f32::from(b.depth)
        };
        let next_depth = if i + 1 < nb {
            f32::from(raw_blocks[i + 1].depth)
        } else {
            f32::from(b.depth)
        };
        let sec_link_frac = sa.link_blocks as f32 * inv_sc;
        let sec_sd_mean = sa.sum_sd * inv_sc;
        let sec_anchor_mean = sa.sum_anchor * inv_sc;
        let sec_comm_mean = sa.sum_comm * inv_sc;
        let in_comment_list = f32::from((b.flags & F_LIST != 0) && b.anc.d_comm < 6);

        let feat: [f32; NUM_FEATURES] = [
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
            b.anc.best_ctd() * inv_max_ctd,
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
            DIST_WEIGHT[b.anc.d_neg as usize],
            DIST_WEIGHT[b.anc.d_pos as usize],
            DIST_WEIGHT[b.anc.d_disc as usize],
            DIST_WEIGHT[b.anc.d_tier as usize],
            DIST_WEIGHT[b.anc.d_comm as usize],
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
            sec_sd_mean,
            sa.sum_neg * inv_sc,
            sa.sum_pos * inv_sc,
            // Group I: Information-Theoretic Page-Anchor BM25/Bloom Topic Cohesion (86..91)
            b.anchor_overlap,
            b.anchor_hits as f32,
            sec_anchor_mean,
            win_avg(&pref_anchor, i, 5),
            rep_anchor_mean,
            // Group J: 1-WL Subtree Isomorphism Template Features (91..97; 96 scale-invariant share)
            wl_rep[0],
            wl_rep[1],
            wl_rep[2],
            wl_rep[3],
            wl_rep[4],
            wl_global_cnt[i] as f32 * inv_nb,
            // Group K: Signal Processing (Haar Wavelets) + Main-Container Group Dominance (97..104)
            haar_diff(&pref_ld, i, 5),
            haar_diff(&pref_w, i, 5),
            haar_diff(&pref_ctd, i, 5),
            group_nl_share,
            in_ma_group_signal,
            ctd_local_ratio,
            nlw as f32 * inv_page_nl_words,
            // Group L: Statistical Linguistics + Section Contrast + Structural Dominance (104..122)
            b.ttr_64,
            f32::from(b.has_price_or_unit),
            f32::from(b.is_kv_pair),
            sa.ell_p as f32 / sa.p_cnt.max(1) as f32,
            sec_link_frac,
            sa.sum_nlw * inv_page_nl_words,
            ((lca_p + 1.0) / (lca_n + 1.0)).min(16.0),
            (f32::from(b.depth) - prev_depth) * inv_max_depth,
            (next_depth - f32::from(b.depth)) * inv_max_depth,
            f32::from(b.ellipsis_p),
            link_dens - sec_link_frac,
            b.stop_dens - sec_sd_mean,
            page_nl_words_f * inv_page_words,
            f32::from(in_ma),
            b.anchor_overlap - sec_anchor_mean,
            in_comment_list,
            sec_comm_mean,
            sec_nl_share,
        ];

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
        if b.flags & (F_NAV | F_ASIDE | F_FOOTER) != 0 {
            sb_flags |= SB_CHROME_LANDMARK;
        }
        if b.default_skip {
            sb_flags |= SB_DEFAULT_SKIP;
        }
        if in_ma {
            sb_flags |= SB_IN_MAIN_ART;
        }
        if b.anc.d_comm < 6 {
            sb_flags |= SB_IN_COMM;
        }

        on_block(
            &feat,
            ScoredBlock {
                owner: b.owner.id(),
                words: w,
                post: 0.5,
                logit: 0.0,
                link_dens,
                anchor_overlap: b.anchor_overlap,
                sec_slot: s_slot,
                lca_dist_prev: b.lca_prev,
                flags: sb_flags,
                rep_gid,
                wl_gid,
            },
        );
    }
    nb
}

/// 切分文档为原子内容块、组装 122 维跨学科纯 DOM 特征并用 AVX2 8 块并行 Stage-1 对称树打分；超限时返回空 `Vec`。
pub(crate) fn extract_and_score_blocks<'a>(
    dom: &'a Html<'a>,
    skipper: &Skipper,
    ctx: &PageContext<'a>,
) -> Vec<ScoredBlock> {
    let mut out = Vec::with_capacity(64);
    let mut batch = Batch8::new();
    let mut lane = 0usize;
    let mut single_feat = [0.0f32; FEAT_STRIDE];

    for_each_block_features(dom, skipper, ctx, |feat, sb| {
        for (col, &val) in batch.cols.iter_mut().zip(feat.iter()) {
            col[lane] = val;
        }
        out.push(sb);
        lane += 1;
        if lane == 8 {
            let res = predict_posterior_batch8(&batch);
            let base = out.len() - 8;
            for k in 0..8 {
                out[base + k].post = res[k].0;
                out[base + k].logit = res[k].1;
            }
            lane = 0;
        }
    });

    if lane > 0 {
        let base = out.len() - lane;
        for k in 0..lane {
            for (dst, col) in single_feat[..NUM_FEATURES].iter_mut().zip(&batch.cols) {
                *dst = col[k];
            }
            let (p, z) = predict_posterior(&single_feat);
            out[base + k].post = p;
            out[base + k].logit = z;
        }
    }
    out
}
