//! DOM 几何与统计结构基元：
//! - HTML5 §15.3 块级呈现边界判定；
//! - Sun, Song, Liao (SIGIR 2011) CETD 复合文本密度（带纯行内叶上界剪枝）；
//! - DEPTA / MDR 宽松重复兄弟组检测（3 指针预滤 + 零 HashMap 栈内排序）；
//! - Web2Text (Vogels et al. WSDM 2018) 精确 DOM-LCA 树边距离与语义容器定位。

use yolowhtml_dom::{Html, NodeId, Tag};

use crate::dom::NodeR;
use crate::extract::Skipper;

use super::lex::Fnv64;

/// HTML5 §15.3 块级呈现边界元素。
#[inline]
pub(crate) fn is_block_boundary(tag: Tag) -> bool {
    use Tag::*;
    matches!(
        tag,
        Address
            | Article
            | Aside
            | Blockquote
            | Body
            | Caption
            | Center
            | Dd
            | Details
            | Dialog
            | Dir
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
            | Legend
            | Li
            | Listing
            | Main
            | Menu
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
            | Br
    )
}

/// 零 `unsafe` IEEE-754 区间归约 + Padé/双曲正切多项式快速自然对数（全正实数最大绝对误差 $< 2 \times 10^{-6}$）。
#[inline]
pub(crate) fn fast_ln(x: f32) -> f32 {
    let adj = x.to_bits().wrapping_add(0x004a_fb0d);
    let exp = ((adj >> 23) as i32) - 127;
    let m = f32::from_bits((adj & 0x007f_ffff) + 0x3f35_04f3);
    let y = (m - 1.0) / (m + 1.0);
    let y2 = y * y;
    let ln_m = 2.0 * y * (1.0 + y2 * (0.333_333_34 + y2 * 0.2));
    (exp as f32) * std::f32::consts::LN_2 + ln_m
}

/// Sun, Song, Liao (SIGIR 2011) CETD 复合文本密度（无分支 `fast_ln` + 纯链接短路径）。
#[inline]
pub(crate) fn compute_ctd(c: f32, lc: f32, t: f32, lt: f32, body_lc_ratio: f32) -> f32 {
    if c <= 0.0 || t <= 0.0 {
        return 0.0;
    }
    let td = c / t;
    let lc_safe = lc.max(1.0);
    let lt_safe = lt.max(1.0);
    let arg = (c / lc_safe) * (t / lt_safe);
    if arg <= 1.0 {
        return td;
    }
    let inner = (c / lc_safe) * c + body_lc_ratio * c + std::f32::consts::E;
    let log_base = fast_ln(inner);
    if log_base <= 1.0 {
        return td;
    }
    td * (fast_ln(arg) / fast_ln(log_base)).max(0.0)
}

/// 全页 CETD 密度表与聚合标量。
pub(crate) struct PageDensities {
    pub ctd: Vec<f32>,
    pub max_td: f32,
    pub max_ntd: f32,
    pub max_ctd: f32,
    pub page_p_chars: usize,
    pub top_art_count: usize,
}

/// 单遍计算全页可见元素 CETD 密度与全局最大标量。
///
/// 对纯行内叶节点（非块边界且无块级后代），`ctd[idx]` 不会被任何块查询；
/// 当 `t == 1` 时数学上有 $\text{ctd} < 4 \cdot \text{td}$（对全部 $c \le 10^6$ 严格成立），
/// 若 `td * 4.0 <= max_ctd` 则可直接省去 3 次 `ln()` 而精确保持 `max_ctd` 不变。
pub(crate) fn compute_page_densities(
    dom: &Html<'_>,
    skipper: &Skipper,
    body_lc_ratio: f32,
) -> PageDensities {
    let n_nodes = dom.len();
    let mut ctd_arr = vec![0.0f32; n_nodes];
    let mut max_td = 1.0f32;
    let mut max_ntd = 1.0f32;
    let mut max_ctd = 1.0f32;
    let mut page_p_chars = 0usize;
    let mut top_art_count = 0usize;

    for &id in skipper.element_order() {
        let node = dom.get(id);
        let (c, lc, lt) = skipper.stats(&node);
        if c == 0 {
            continue;
        }
        let Some(tag) = node.tag() else { continue };
        let t = skipper.visible_tags(&node);
        let cf = c as f32;
        let tf = t as f32;
        let td = cf / tf;
        let ntd = c.saturating_sub(lc) as f32 / tf;
        let is_struct = is_block_boundary(tag) || skipper.has_block_descendant(&node);
        let need_ctd = is_struct || t > 1 || td * 4.0 > max_ctd;
        let ctd = if need_ctd {
            compute_ctd(cf, lc as f32, tf, lt as f32, body_lc_ratio)
        } else {
            0.0
        };
        if is_struct {
            ctd_arr[id.index()] = ctd;
        }
        if tag != Tag::Html && tag != Tag::Body {
            if td > max_td {
                max_td = td;
            }
            if ntd > max_ntd {
                max_ntd = ntd;
            }
            if ctd > max_ctd {
                max_ctd = ctd;
            }
        }
        if tag == Tag::P && !skipper.skip_in_mode(&node, false, 0) {
            page_p_chars += c.saturating_sub(lc);
        } else if tag == Tag::Article
            && c.saturating_sub(lc) >= 60
            && !node.ancestors().any(|a| a.tag() == Some(Tag::Article))
        {
            top_art_count += 1;
        }
    }

    PageDensities {
        ctd: ctd_arr,
        max_td,
        max_ntd,
        max_ctd,
        page_p_chars,
        top_art_count,
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RepGroup {
    pub items: u32,
    pub total_chars: u32,
    pub link_chars: u32,
    pub with_image: u32,
    pub len_cv: f32,
    pub is_article: bool,
}

/// 融合 DEPTA 宽松重复兄弟组 + 1-WL（Weisfeiler-Lehman 1968）子树同构哈希与结构模板组。
///
/// 在单遍自底向上后序遍历中同时计算：
/// 1. 节点 64-bit 1-WL 结构子树签名（不依赖 CSS 类名，精准捕获 Tailwind/CSS-in-JS/无类名卡片网格）；
/// 2. 兄弟级 DEPTA 重复组（`rep_group_of` / `rep_groups`）；
/// 3. 兄弟级 1-WL 结构同构组（`wl_group_of` / `wl_groups`）。
pub(crate) struct Templates {
    pub rep_group_of: Vec<u32>,
    pub rep_groups: Vec<RepGroup>,
    pub wl_hash: Vec<u64>,
    pub wl_group_of: Vec<u32>,
    pub wl_groups: Vec<RepGroup>,
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn push_sibling_groups(
    dom: &Html<'_>,
    skipper: &Skipper,
    pairs: &mut [(u64, NodeId)],
    group_of: &mut [u32],
    groups: &mut Vec<RepGroup>,
) {
    if pairs.len() < 3 {
        return;
    }
    if pairs.len() == 3 {
        if pairs[0].0 != pairs[1].0 || pairs[1].0 != pairs[2].0 {
            return;
        }
    } else {
        pairs.sort_unstable_by_key(|&(h, _)| h);
    }
    let mut start = 0;
    while start < pairs.len() {
        let key = pairs[start].0;
        let mut end = start + 1;
        while end < pairs.len() && pairs[end].0 == key {
            end += 1;
        }
        let len = end - start;
        if len >= 3 {
            let k = len as u32;
            let mut total_chars = 0u32;
            let mut link_chars = 0u32;
            let mut with_image = 0u32;
            let mut sum = 0.0f64;
            let mut sum_sq = 0.0f64;
            let first_tag = dom.get(pairs[start].1).tag();
            for &(_, cid) in &pairs[start..end] {
                let node = dom.get(cid);
                let (ch, lch, _) = skipper.stats(&node);
                let (_, _, imgs) = skipper.link_stats(&node);
                total_chars = total_chars.saturating_add(ch as u32);
                link_chars = link_chars.saturating_add(lch as u32);
                if imgs > 0 {
                    with_image += 1;
                }
                let x = ch as f64;
                sum += x;
                sum_sq += x * x;
            }
            let mean = sum / f64::from(k);
            let var = (sum_sq / f64::from(k) - mean * mean).max(0.0);
            let cv = (var.sqrt() / mean.max(1.0)) as f32;
            let gid = groups.len() as u32;
            groups.push(RepGroup {
                items: k,
                total_chars,
                link_chars,
                with_image,
                len_cv: cv,
                is_article: first_tag == Some(Tag::Article),
            });
            for &(_, cid) in &pairs[start..end] {
                group_of[cid.index()] = gid;
            }
        }
        start = end;
    }
}

/// 单遍后序（`element_order().iter().rev()`）零 HashMap 构建 DEPTA + 1-WL 模板结构表。
pub(crate) fn build_templates(dom: &Html<'_>, skipper: &Skipper) -> Templates {
    let n = dom.len();
    let mut rep_group_of = vec![u32::MAX; n];
    let mut rep_groups = Vec::new();
    let mut wl_hash = vec![0u64; n];
    let mut wl_group_of = vec![u32::MAX; n];
    let mut wl_groups = Vec::new();
    let mut depta_pairs: Vec<(u64, NodeId)> = Vec::with_capacity(32);
    let mut wl_pairs: Vec<(u64, NodeId)> = Vec::with_capacity(32);

    for &pid in skipper.element_order().iter().rev() {
        let parent = dom.get(pid);
        let Some(p_tag) = parent.tag() else { continue };
        let (p_chars, _, p_links) = skipper.stats(&parent);
        let (_, _, p_imgs) = skipper.link_stats(&parent);
        if p_chars == 0 && p_tag != Tag::Img {
            continue;
        }

        let mut xor_acc = 0u64;
        let mut sum_acc = 0u64;
        let mut vis_ch = 0u32;

        if let Some(c1) = parent.first_child() {
            let may_have_3 = c1.next_sibling().and_then(|c2| c2.next_sibling()).is_some();

            if may_have_3 && p_chars > 0 {
                depta_pairs.clear();
                wl_pairs.clear();
                for c in parent.children() {
                    let Some(el) = c.as_element() else { continue };
                    let c_tag = el.tag();
                    let c_chars = skipper.visible_chars(&c);
                    let ch_hash = wl_hash[c.id().index()];
                    if c_chars > 0 || c_tag == Tag::Img {
                        let mh = mix64(ch_hash);
                        xor_acc ^= mh;
                        sum_acc = sum_acc.wrapping_add(mh);
                        vis_ch += 1;
                    }
                    if c_chars == 0 {
                        continue;
                    }
                    let mut h = Fnv64::new();
                    h.write_u16(c_tag as u16);
                    if el.has_attrs()
                        && let Some(cls) = el.attr("class")
                        && let Some(first) = cls.split_ascii_whitespace().next()
                    {
                        let stem = first.trim_end_matches(|ch: char| ch.is_ascii_digit());
                        h.write_bytes(stem.as_bytes());
                    }
                    depta_pairs.push((h.finish(), c.id()));
                    wl_pairs.push((ch_hash, c.id()));
                }
                push_sibling_groups(
                    dom,
                    skipper,
                    &mut depta_pairs,
                    &mut rep_group_of,
                    &mut rep_groups,
                );
                push_sibling_groups(
                    dom,
                    skipper,
                    &mut wl_pairs,
                    &mut wl_group_of,
                    &mut wl_groups,
                );
            } else {
                for c in parent.children() {
                    let Some(c_tag) = c.tag() else { continue };
                    if skipper.visible_chars(&c) > 0 || c_tag == Tag::Img {
                        let mh = mix64(wl_hash[c.id().index()]);
                        xor_acc ^= mh;
                        sum_acc = sum_acc.wrapping_add(mh);
                        vis_ch += 1;
                    }
                }
            }
        }

        let deg_b: u64 = match vis_ch {
            0 => 0,
            1 => 1,
            2 => 2,
            3..=4 => 3,
            5..=8 => 4,
            _ => 5,
        };
        let base = ((p_tag as u64) << 8)
            | (deg_b << 2)
            | (u64::from(p_links > 0) << 1)
            | u64::from(p_imgs > 0 || p_tag == Tag::Img);
        wl_hash[pid.index()] = mix64(base ^ xor_acc ^ sum_acc.rotate_left(17));
    }

    Templates {
        rep_group_of,
        rep_groups,
        wl_hash,
        wl_group_of,
        wl_groups,
    }
}

/// 两个 DOM 节点的精确树边距离（LCA 距离，Web2Text WSDM 2018；单测对照 Euler-Tour O(1) 实现用）。
#[cfg(test)]
pub(crate) fn tree_lca_distance(
    mut a: NodeR<'_>,
    mut da: u16,
    mut b: NodeR<'_>,
    mut db: u16,
) -> u16 {
    let mut dist = 0u16;
    while da > db {
        if let Some(p) = a.parent() {
            a = p;
            da -= 1;
            dist += 1;
        } else {
            break;
        }
    }
    while db > da {
        if let Some(p) = b.parent() {
            b = p;
            db -= 1;
            dist += 1;
        } else {
            break;
        }
    }
    while a.id() != b.id() {
        match (a.parent(), b.parent()) {
            (Some(pa), Some(pb)) => {
                a = pa;
                b = pb;
                dist += 2;
            }
            _ => break,
        }
    }
    dist
}

/// 寻找块的语义结构容器（最多向上查 16 层；利用子树可见字数沿祖先单调非减性质在超限时立即早停）。
pub(crate) fn enclosing_section<'a>(
    owner: NodeR<'a>,
    body_id: NodeId,
    cap_chars: usize,
    skipper: &Skipper,
) -> NodeR<'a> {
    let own_chars = skipper.visible_chars(&owner);
    let mut best = owner;
    for a in owner.ancestors().take(16) {
        if a.id() == body_id {
            break;
        }
        let Some(tag) = a.tag() else { continue };
        let c = skipper.visible_chars(&a);
        if c > cap_chars {
            break;
        }
        if c > own_chars {
            best = a;
            if matches!(
                tag,
                Tag::Section
                    | Tag::Article
                    | Tag::Aside
                    | Tag::Nav
                    | Tag::Footer
                    | Tag::Header
                    | Tag::Main
                    | Tag::Ul
                    | Tag::Ol
                    | Tag::Table
            ) {
                return a;
            }
        }
    }
    best
}
