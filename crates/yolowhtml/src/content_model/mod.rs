//! 统计 DOM 块内容模型：融合领域不变数学特征（CETD / jusText / DEPTA / MSS / Web2Text）、
//! L1 缓存驻留零分支对称决策树（CatBoost, NeurIPS 2018）、精确贝叶斯 F1 最优阈值
//! （Lipton et al. ECML-PKDD 2014）、DOM-LCA 调制 Viterbi 解码（Vogels et al. WSDM 2018）
//! 以及 DOM 结构一致性掩码层。

mod blocks;
pub(crate) mod decode;
pub(crate) mod features;
mod lex;
mod lex_dict;
mod stage2;
mod structure;
#[cfg(test)]
mod tests;
mod weights;

use yolowhtml_dom::{Html, NodeId, Tag};

use crate::dom::NodeR;
use crate::extract::{Skipper, is_disclosure_header};

use decode::{bayes_f1_threshold, viterbi_dom_lca};
use features::{
    PageContext, SB_CHROME_LANDMARK, SB_CODE, SB_DEFAULT_SKIP, SB_ELLIPSIS_P, SB_HAS_LINK,
    SB_HEADING, SB_P_TAG, SB_SEC_COMMENTS, SB_TABLE, SB_TITLE_HEADING, ScoredBlock,
    extract_and_score_blocks,
};
use weights::{BAYES_SCALE, VITERBI_LAM0, VITERBI_LAM1};

/// 块自身的直接行内内容被选中输出。
const KEEP_OWN: u8 = 1 << 0;
/// 至少有一个后代块被选中，渲染器需进入该容器遍历子块。
const HAS_DESC: u8 = 1 << 1;
/// 原子结构单元（数据表、代码块、图注、标题、公式、手风琴标题、编辑引文、作者列表、独立正文图）。
const KEEP_WHOLE: u8 = 1 << 2;

/// 至少需要这么多块和词才启用统计决策；极短合成片段沿用确定性 HTML5 与 `unmarked_root` 规则。
const MIN_MODEL_BLOCKS: usize = 8;
const MIN_MODEL_WORDS: u32 = 20;
/// 若全页最高块后验低于此下限，说明模型未发现明确正文（例如正文被误标为 `.sidebar-layout`
/// 或 SPA 加载外壳），回退给确定性放宽/隐藏/`<noscript>` 兜底链，避免贝叶斯阈值下漂拉入导航。
const MIN_MAX_POSTERIOR: f32 = 0.25;

/// DOM 节点级渲染掩码（按 `NodeId` 索引，O(1) 查询）。
pub(crate) struct NodeMask {
    bits: Vec<u8>,
}

impl NodeMask {
    #[inline]
    pub(crate) fn keep_own(&self, node: &NodeR<'_>) -> bool {
        self.bits
            .get(node.id().index())
            .is_some_and(|&b| b & (KEEP_OWN | KEEP_WHOLE) != 0)
    }

    #[inline]
    pub(crate) fn keep_whole(&self, node: &NodeR<'_>) -> bool {
        self.bits
            .get(node.id().index())
            .is_some_and(|&b| b & KEEP_WHOLE != 0)
    }

    #[inline]
    pub(crate) fn visit(&self, node: &NodeR<'_>) -> bool {
        self.bits.get(node.id().index()).is_some_and(|&b| b != 0)
    }

    #[inline]
    fn mark(&mut self, id: NodeId, flag: u8) {
        if let Some(slot) = self.bits.get_mut(id.index()) {
            *slot |= flag;
        }
    }

    fn mark_and_propagate(&mut self, node: NodeR<'_>, flag: u8, body_id: NodeId) {
        self.mark(node.id(), flag);
        for a in node.ancestors() {
            let ai = a.id().index();
            if self.bits[ai] & HAS_DESC != 0 {
                break;
            }
            self.bits[ai] |= HAS_DESC;
            if a.id() == body_id {
                break;
            }
        }
    }
}

/// 统计正文选择入口：返回 `Some(NodeMask)` 表示采用统计掩码渲染；
/// 返回 `None` 表示页面过短、超限或全页低置信，交由确定性规则与兜底链处理。
pub(crate) fn select_mask<'a>(
    dom: &'a Html<'a>,
    skipper: &Skipper,
    ctx: &PageContext<'a>,
) -> Option<NodeMask> {
    let mut blocks = extract_and_score_blocks(dom, skipper, ctx);
    let n = blocks.len();
    if n < MIN_MODEL_BLOCKS {
        return None;
    }
    let total_words: u32 = blocks
        .iter()
        .fold(0u32, |acc, b| acc.saturating_add(b.words));
    if total_words < MIN_MODEL_WORDS {
        return None;
    }

    // 第二阶段：双向 RTS Tree-LCA 指数平滑 + Empirical Bayes 容器/模板池化 + 深度 4 对称树残差精修
    stage2::refine(&mut blocks);

    let mut max_post = 0.0f32;
    let mut max_non_chrome = 0.0f32;
    let mut has_non_chrome = false;
    let mut has_table = false;
    let mut has_code = false;
    let mut has_sec_comm = false;
    let mut has_ellipsis_p = false;
    for b in &blocks {
        if b.post > max_post {
            max_post = b.post;
        }
        if b.flags & SB_CHROME_LANDMARK == 0 {
            has_non_chrome = true;
            if b.post > max_non_chrome {
                max_non_chrome = b.post;
            }
        }
        has_table |= b.flags & SB_TABLE != 0;
        has_code |= b.flags & SB_CODE != 0;
        has_sec_comm |= b.flags & SB_SEC_COMMENTS != 0;
        has_ellipsis_p |= b.flags & SB_ELLIPSIS_P != 0;
    }
    let effective_max = if has_non_chrome {
        max_non_chrome
    } else {
        max_post
    };
    if effective_max < MIN_MAX_POSTERIOR {
        return None;
    }

    let tau = bayes_f1_threshold(&blocks, BAYES_SCALE);
    let mut kept = viterbi_dom_lca(&blocks, tau, VITERBI_LAM0, VITERBI_LAM1);

    // 显式 HTML5 框架地标（`<nav>`/`<aside>`/`<footer>` 且已被 `landmark_is_content` 排除为默认跳过）
    // 在 145 万跨语料块上正文率不足 1%：当外部正文已存在（>= 15 词）时，过滤低置信地标噪声（如年龄门页脚版权块）。
    {
        const CHROME_SKIP: u16 = SB_CHROME_LANDMARK | SB_DEFAULT_SKIP;
        let outside_words: u32 = blocks
            .iter()
            .enumerate()
            .filter(|&(i, b)| kept[i] && (b.flags & CHROME_SKIP) != CHROME_SKIP)
            .map(|(_, b)| b.words)
            .sum();
        if outside_words >= 15 {
            for (i, b) in blocks.iter().enumerate() {
                if (b.flags & CHROME_SKIP) == CHROME_SKIP && b.post < 0.75 {
                    kept[i] = false;
                }
            }
        }
    }

    // 显式 `<section class="comments">` / `<section id="comments">` 外已有成段正文时，
    // 评论节不并入正文（与 `coverage` 的 `comments_omitted` 语义一致，不误伤 `div`/`article` 论坛楼层）。
    if has_sec_comm {
        let outside_words: u32 = blocks
            .iter()
            .enumerate()
            .filter(|&(i, b)| kept[i] && b.flags & SB_SEC_COMMENTS == 0)
            .map(|(_, b)| b.words)
            .sum();
        if outside_words >= 30 {
            for (i, b) in blocks.iter().enumerate() {
                if b.flags & SB_SEC_COMMENTS != 0 {
                    kept[i] = false;
                }
            }
        }
    }

    // 通用结构去重：1) 丢弃以省略号结尾、且内容已在正文非截断段落中完整出现的冗余导语摘要；
    // 2) 当单篇声明文章已存在非重复标题与成段正文时，过滤侧栏/底部由重复截断卡片组成的"更多报道"栏。
    if has_ellipsis_p {
        drop_duplicate_teasers(dom, &blocks, &mut kept);
        if ctx.has_og_article {
            drop_ellipsis_card_rails(dom, &blocks, &mut kept);
        }
    }

    if !kept.iter().any(|&k| k) {
        return None;
    }

    let body = dom.body();
    let strict_limit = Skipper::strict_limit_for(skipper.content_chars(&body));
    let mut mask = NodeMask {
        bits: vec![0u8; dom.len()],
    };

    // 1. 原子数据表一致性（每张表仅检查一次 is_data_table，仅在存在表格块时运行）
    if has_table {
        apply_atomic_tables(dom, body.id(), &blocks, tau, &mut kept, &mut mask);
    }

    // 2. 原子代码块一致性（仅在存在代码块时运行）
    if has_code {
        apply_atomic_code(dom, body.id(), &blocks, tau, &mut kept, &mut mask);
    }

    // 3. 写入块级 `KEEP_OWN` 并向上传播 `HAS_DESC`
    let mut any_kept = false;
    for (i, b) in blocks.iter().enumerate() {
        if kept[i] {
            mask.mark_and_propagate(dom.get(b.owner), KEEP_OWN, body.id());
            any_kept = true;
        }
    }
    if !any_kept && !mask.bits.iter().any(|&b| b & KEEP_WHOLE != 0) {
        return None;
    }

    // 4. 在活跃正文区域内保全结构化元素（标题、图注、内容侧注、作者列表、编辑引文、公式、手风琴、内容图）
    rescue_structured_media(body, body.id(), skipper, strict_limit, &mut mask);

    Some(mask)
}

/// 提取节点前 `max_chars` 个小写字母数字字符用于导语去重，避免在超长 `<p>` 上分配数十 KB 字符串。
fn norm_alnum_capped(node: NodeR<'_>, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(256));
    let mut count = 0usize;
    for d in node.descendants() {
        let Some(t) = d.as_text() else { continue };
        for c in t.chars() {
            if c.is_alphanumeric() {
                for lc in c.to_lowercase() {
                    out.push(lc);
                    count += 1;
                    if count >= max_chars {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// 丢弃截断导语摘要（以 `...`/`…` 结尾且正文里已存在完整对应段落的冗余 `<p>`）。
///
/// 按唯一 `owner` 节点 O(1) 位图去重：含大量 `<br>` 的单个长 `<p>` 只归一化一次，
/// 且命中重复时一并清除共享该 `owner` 的全部块，杜绝 $O(K^2 L)$ 退化、自匹配与 `<br>` 残留。
fn drop_duplicate_teasers(dom: &Html<'_>, blocks: &[ScoredBlock], kept: &mut [bool]) {
    const MAX_NORM_CHARS: usize = 1024;
    const SEEN_FULL: u8 = 1 << 0;
    const SEEN_TEASER: u8 = 1 << 1;

    let mut seen = vec![0u8; dom.len()];
    let mut teasers: Vec<NodeId> = Vec::new();
    let mut full_keys: Vec<(NodeId, String)> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        if !kept[i] || b.flags & SB_P_TAG == 0 || b.words < 12 {
            continue;
        }
        let oi = b.owner.index();
        if b.flags & SB_ELLIPSIS_P != 0 {
            if b.words <= 260 && seen[oi] & SEEN_TEASER == 0 {
                seen[oi] |= SEEN_TEASER;
                teasers.push(b.owner);
            }
        } else if seen[oi] & SEEN_FULL == 0 {
            seen[oi] |= SEEN_FULL;
            let k = norm_alnum_capped(dom.get(b.owner), MAX_NORM_CHARS);
            if k.len() >= 60 {
                full_keys.push((b.owner, k));
            }
        }
    }
    if teasers.is_empty() || full_keys.is_empty() {
        return;
    }
    let has_other_title_h = blocks
        .iter()
        .enumerate()
        .any(|(i, b)| kept[i] && b.flags & SB_TITLE_HEADING != 0);
    for t_owner in teasers {
        let t_node = dom.get(t_owner);
        let tk = norm_alnum_capped(t_node, MAX_NORM_CHARS);
        let Some((t_cut, _)) = tk.char_indices().nth(60) else {
            continue;
        };
        let t_prefix = &tk[..t_cut];
        let t_art = t_node
            .ancestors()
            .find(|a| a.tag() == Some(Tag::Article))
            .map(|a| a.id());
        let duplicated = full_keys.iter().any(|(f_owner, fk)| {
            if *f_owner == t_owner {
                return false;
            }
            if let Some(aid) = t_art
                && dom.get(*f_owner).ancestors().any(|a| a.id() == aid)
            {
                return false;
            }
            let f_prefix = fk
                .char_indices()
                .nth(60)
                .map_or(fk.as_str(), |(c, _)| &fk[..c]);
            tk.contains(f_prefix) || fk.contains(t_prefix)
        });
        if duplicated {
            // 清除共享该 `t_owner` 的全部块（含 `<br>` 切分出的全部子块），避免 `KEEP_OWN` 残留整段导语
            for (bi, b) in blocks.iter().enumerate() {
                if b.owner == t_owner {
                    kept[bi] = false;
                }
            }
            // 若该导语 `<article>` 内含与页面 `<title>` 匹配的主标题且正文里无主标题，保全该标题
            if !has_other_title_h && let Some(aid) = t_art {
                for (hi, hb) in blocks.iter().enumerate() {
                    if hb.flags & SB_TITLE_HEADING != 0
                        && dom.get(hb.owner).ancestors().any(|a| a.id() == aid)
                    {
                        kept[hi] = true;
                        break;
                    }
                }
            }
        }
    }
}

/// 当声明文章页已有非卡片栏标题与成段正文时，过滤侧栏/底部由重复截断卡片组成的推荐新闻栏。
fn drop_ellipsis_card_rails(dom: &Html<'_>, blocks: &[ScoredBlock], kept: &mut [bool]) {
    let mut max_gid: Option<usize> = None;
    for (i, b) in blocks.iter().enumerate() {
        if kept[i] && b.rep_gid != u16::MAX {
            let g = usize::from(b.rep_gid);
            max_gid = Some(max_gid.map_or(g, |m| m.max(g)));
        }
    }
    let Some(mg) = max_gid else { return };
    let mut stats = vec![(0u32, 0u32, 0u32, usize::MAX); mg + 1]; // (ell_p, tot_p, link_b, first_i)
    for (i, b) in blocks.iter().enumerate() {
        if !kept[i] || b.rep_gid == u16::MAX {
            continue;
        }
        let s = &mut stats[usize::from(b.rep_gid)];
        if b.flags & SB_ELLIPSIS_P != 0 {
            s.0 += 1;
        }
        if b.flags & SB_P_TAG != 0 {
            s.1 += 1;
        }
        if b.flags & SB_HAS_LINK != 0 {
            s.2 += 1;
        }
        if s.3 == usize::MAX {
            s.3 = i;
        }
    }
    let mut suppress = vec![false; mg + 1];
    let mut any_sup = false;
    for (g, &(ell_p, tot_p, link_b, _)) in stats.iter().enumerate() {
        if ell_p >= 3 && ell_p * 5 >= tot_p * 3 && link_b >= 3 {
            suppress[g] = true;
            any_sup = true;
        }
    }
    if !any_sup {
        return;
    }
    // 确认在待过滤卡片栏之外确实存在与标题匹配的主标题及成段正文（避免误伤纯列表/聚合页）
    let mut has_main_title = false;
    let mut non_rail_words = 0u32;
    for (i, b) in blocks.iter().enumerate() {
        if b.rep_gid != u16::MAX
            && suppress
                .get(usize::from(b.rep_gid))
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        if b.flags & SB_TITLE_HEADING != 0 {
            has_main_title = true;
        }
        if kept[i] {
            non_rail_words = non_rail_words.saturating_add(b.words);
        }
    }
    if !has_main_title || non_rail_words < 80 {
        return;
    }
    for (i, b) in blocks.iter().enumerate() {
        if b.rep_gid != u16::MAX
            && suppress
                .get(usize::from(b.rep_gid))
                .copied()
                .unwrap_or(false)
        {
            kept[i] = false;
        }
    }
    // 若该卡片栏紧接在同栏小标题（如 `<h3>International</h3>`）之后，一并去掉孤立栏目标题
    for (g, &(_, _, _, first_i)) in stats.iter().enumerate() {
        if !suppress[g] || first_i == 0 || first_i == usize::MAX {
            continue;
        }
        let prev = first_i - 1;
        let pb = &blocks[prev];
        if !kept[prev] || pb.flags & SB_HEADING == 0 || pb.flags & SB_TITLE_HEADING != 0 {
            continue;
        }
        let h_parent = dom.get(pb.owner).parent().map(|p| p.id());
        let in_same_col = h_parent.is_some_and(|hp| {
            dom.get(blocks[first_i].owner)
                .ancestors()
                .take(4)
                .any(|a| a.id() == hp)
        });
        if in_same_col {
            kept[prev] = false;
        }
    }
}

/// 判定 `table` 是否为数据表（至少 2 行且至少一行有 ≥2 个 `td`/`th`；迭代遍历，免疫深层嵌套）。
fn is_data_table(table: NodeR<'_>) -> bool {
    let mut rows = 0usize;
    let mut max_cols = 0usize;
    let mut stack = vec![table];
    while let Some(node) = stack.pop() {
        for c in node.children() {
            match c.tag() {
                Some(Tag::Tr) => {
                    let cols = c
                        .children()
                        .filter(|td| matches!(td.tag(), Some(Tag::Td | Tag::Th)))
                        .count();
                    if cols > 0 {
                        rows += 1;
                        if cols > max_cols {
                            max_cols = cols;
                        }
                        if rows >= 2 && max_cols >= 2 {
                            return true;
                        }
                    }
                }
                Some(Tag::Table) | None => {}
                Some(_) => stack.push(c),
            }
        }
    }
    rows >= 2 && max_cols >= 2
}

const NOT_DATA_TABLE: u32 = u32::MAX - 1;

fn apply_atomic_tables(
    dom: &Html<'_>,
    body_id: NodeId,
    blocks: &[ScoredBlock],
    tau: f64,
    kept: &mut [bool],
    mask: &mut NodeMask,
) {
    let mut table_slot = vec![u32::MAX; dom.len()];
    let mut tables: Vec<(NodeId, f64)> = Vec::new();
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        if b.flags & SB_TABLE == 0 {
            continue;
        }
        let node = dom.get(b.owner);
        let mut found = None;
        let mut nested = false;
        for a in std::iter::once(node).chain(node.ancestors().take(16)) {
            if a.tag() == Some(Tag::Table) {
                if found.is_some() {
                    nested = true;
                    break;
                }
                found = Some(a);
            }
        }
        if nested {
            continue;
        }
        let Some(tbl) = found else { continue };
        let ti = tbl.id().index();
        let slot = match table_slot[ti] {
            NOT_DATA_TABLE => continue,
            u32::MAX => {
                if !is_data_table(tbl) {
                    table_slot[ti] = NOT_DATA_TABLE;
                    continue;
                }
                let s = tables.len() as u32;
                table_slot[ti] = s;
                tables.push((tbl.id(), 0.0));
                s
            }
            s => s,
        };
        let gain = f64::from(b.words.max(1)) * (f64::from(b.post) - tau);
        tables[slot as usize].1 += gain;
        entries.push((slot, i as u32));
    }
    for &(tid, gain) in &tables {
        if gain >= 0.0 {
            mask.mark_and_propagate(dom.get(tid), KEEP_WHOLE, body_id);
        }
    }
    for (slot, bi) in entries {
        kept[bi as usize] = tables[slot as usize].1 >= 0.0;
    }
}

fn apply_atomic_code(
    dom: &Html<'_>,
    body_id: NodeId,
    blocks: &[ScoredBlock],
    tau: f64,
    kept: &mut [bool],
    mask: &mut NodeMask,
) {
    let mut code_slot = vec![u32::MAX; dom.len()];
    let mut groups: Vec<(NodeId, f64, bool)> = Vec::new();
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        if b.flags & SB_CODE == 0 {
            continue;
        }
        let node = dom.get(b.owner);
        let code_root = std::iter::once(node)
            .chain(node.ancestors().take(8))
            .find(|a| a.tag() == Some(Tag::Pre));
        let Some(root) = code_root else { continue };
        let ri = root.id().index();
        let slot = if code_slot[ri] == u32::MAX {
            let s = groups.len() as u32;
            code_slot[ri] = s;
            groups.push((root.id(), 0.0, false));
            s
        } else {
            code_slot[ri]
        };
        let g = &mut groups[slot as usize];
        g.1 += f64::from(b.words.max(1)) * (f64::from(b.post) - tau);
        g.2 |= kept[i];
        entries.push((slot, i as u32));
    }
    for &(rid, gain, any_k) in &groups {
        if any_k || gain >= 0.0 {
            mask.mark_and_propagate(dom.get(rid), KEEP_WHOLE, body_id);
        }
    }
    for (slot, bi) in entries {
        let g = groups[slot as usize];
        if g.2 || g.1 >= 0.0 {
            kept[bi as usize] = true;
        }
    }
}

/// 紧致内嵌引文包装器（与 `extract.rs` 口径一致：仅含 `<blockquote>` 及可选加载 `<script>` 的 `embed` 容器）。
fn is_compact_embed_quote(node: &NodeR<'_>, el: yolowhtml_dom::Element<'_>) -> bool {
    matches!(el.tag(), Tag::Div | Tag::Section)
        && el
            .attr("class")
            .is_some_and(|s| crate::classes::contains_ascii_ci(s, "embed"))
        && node.children().any(|n| n.tag() == Some(Tag::Blockquote))
        && node.children().all(|n| {
            n.is_comment()
                || n.as_text().is_some_and(|t| t.trim().is_empty())
                || matches!(n.tag(), Some(Tag::Blockquote | Tag::Script))
        })
}

/// 仅在已包含保留正文的活跃容器内保全结构化正文元素，不进入未选中的导航/侧栏/页脚/推荐区（显式栈迭代遍历）。
fn rescue_structured_media(
    root: NodeR<'_>,
    body_id: NodeId,
    skipper: &Skipper,
    strict_limit: usize,
    mask: &mut NodeMask,
) {
    let has_math = skipper.has_math();
    let mut stack = Vec::with_capacity(64);
    stack.push(root);

    while let Some(node) = stack.pop() {
        if !mask.visit(&node) || mask.keep_whole(&node) {
            continue;
        }
        let is_semantic_body = matches!(
            node.tag(),
            Some(Tag::Article | Tag::Main | Tag::Section | Tag::Figure)
        );
        let in_body_root = node.id() == body_id;

        // 预扫一次兄弟掩码区间，将子循环内的 O(deg²) 兄弟检查降为 O(deg)（Wikipedia 等宽容器收益显著）
        let mut first_kept = usize::MAX;
        let mut last_kept = 0usize;
        let mut kept_cnt = 0usize;
        if !in_body_root {
            for (idx, sib) in node.children().enumerate() {
                if sib.is_element() && mask.visit(&sib) {
                    if first_kept == usize::MAX {
                        first_kept = idx;
                    }
                    last_kept = idx;
                    kept_cnt += 1;
                }
            }
        }

        let base_len = stack.len();
        for (idx, c) in node.children().enumerate() {
            let Some(el) = c.as_element() else { continue };
            let tag = el.tag();
            let visited = mask.visit(&c);

            // 1. `<figure>`（含无图注图片与文章尾部图注）
            if tag == Tag::Figure {
                let has_other_kept = kept_cnt > usize::from(visited);
                if (visited || is_semantic_body || (!in_body_root && has_other_kept))
                    && !skipper.skip_in_mode(&c, true, strict_limit)
                {
                    mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                }
                continue;
            }

            // 2. 结构标题（h1–h6 及 cms_subheadline）：仅当紧邻后续兄弟为已保留正文时保全
            let is_h_tag = matches!(
                tag,
                Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6
            );
            if !visited
                && (is_h_tag || (el.has_attrs() && crate::dom::is_heading(&c)))
                && has_adjacent_kept_following(c, mask)
                && !skipper.skip_in_mode(&c, true, strict_limit)
            {
                let txt = c.text();
                if !txt.trim().is_empty() && !lex::is_noise_heading_text(&txt) {
                    mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                    continue;
                }
            }

            // 2b. `<article>` 内部直接 `<header>` 中的主标题
            if tag == Tag::Header
                && node.tag() == Some(Tag::Article)
                && !visited
                && has_adjacent_kept_following(c, mask)
                && !skipper.skip_in_mode(&c, false, 0)
            {
                for hc in c.children() {
                    if matches!(
                        hc.tag(),
                        Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
                    ) && !skipper.skip_in_mode(&hc, true, strict_limit)
                    {
                        let txt = hc.text();
                        if !txt.trim().is_empty() && !lex::is_noise_heading_text(&txt) {
                            mask.mark_and_propagate(hc, KEEP_WHOLE, body_id);
                        }
                    }
                }
                continue;
            }

            // 3. 经 `landmark_is_content` 明确认定为正文的 `<aside>`
            if tag == Tag::Aside && !visited && !skipper.skip_in_mode(&c, false, 0) {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 4. 正文区内的作者署名列表
            if !visited
                && !in_body_root
                && el.has_attrs()
                && crate::classes::is_author_list(el)
                && !skipper.is_hard_skip_node(&c)
            {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 5. 紧致编辑引文包装器（如 `social-media-embed` 包裹的目击者引用）
            if !visited && !in_body_root && el.has_attrs() && is_compact_embed_quote(&c, el) {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 6. 手风琴/FAQ 披露标题按钮
            if tag == Tag::Button && is_disclosure_header(&c) {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 7. 公式节点
            if has_math && crate::math::math_of(&c).is_some() {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 8. 独立无字正文图片容器（先判廉价的标签/可见字数/图数条件，再调用昂贵的 skip_in_mode）
            if !visited
                && !in_body_root
                && (tag == Tag::Img
                    || (skipper.visible_chars(&c) == 0 && skipper.link_stats(&c).2 > 0))
                && (is_semantic_body || (idx > first_kept && idx < last_kept))
                && !skipper.skip_in_mode(&c, true, strict_limit)
            {
                mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                continue;
            }

            // 9. 严格夹在已保留正文上下兄弟之间的相册缩略图网格 / `<main>` 内分类目录列表
            // （与 `extract.rs` 的缩略图卡片与主区目录口径一致，排除 `NEG`/`DISCARD`/`COMMENTS` 与软跳过菜单）。
            if !visited
                && !in_body_root
                && matches!(tag, Tag::Ul | Tag::Ol)
                && idx > first_kept
                && idx < last_kept
                && skipper.class_bits(&c) & crate::classes::NEG == 0
                && skipper.features(&c) & (crate::features::DISCARD | crate::features::COMMENTS)
                    == 0
                && !skipper.skip_in_mode(&c, false, 0)
            {
                let (_, _, links) = skipper.stats(&c);
                let (_, _, imgs) = skipper.link_stats(&c);
                let is_thumb_grid = links >= 3 && imgs >= 3 && imgs * 2 >= links;
                if node.tag() == Some(Tag::Main) || is_thumb_grid {
                    mask.mark_and_propagate(c, KEEP_WHOLE, body_id);
                    continue;
                }
            }

            if visited {
                stack.push(c);
            }
        }
        stack[base_len..].reverse();
    }
}

fn has_adjacent_kept_following(child: NodeR<'_>, mask: &NodeMask) -> bool {
    let mut seen_el = 0usize;
    let mut next = child.next_sibling();
    while let Some(sib) = next {
        if sib.is_element() {
            if mask.visit(&sib) {
                return true;
            }
            if matches!(
                sib.tag(),
                Some(Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6)
            ) {
                return false;
            }
            seen_el += 1;
            if seen_el >= 4 {
                return false;
            }
        }
        next = sib.next_sibling();
    }
    false
}
