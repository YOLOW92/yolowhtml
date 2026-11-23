//! L1 缓存驻留零分支对称决策树推理（CatBoost Oblivious Trees, Prokhorenkova et al. NeurIPS 2018）+
//! 精确贝叶斯 F1 最优阈值（Lipton et al. ECML-PKDD 2014）+
//! Web2Text DOM-LCA 二元势精确二态 Viterbi 解码（Vogels et al. WSDM 2018）。

use super::features::ScoredBlock;
use super::weights::{BASE_LOGIT, INV_TEMP, LEAF_INV_SCALE, TREES};

/// 2 的幂对齐栈缓冲宽度（>= `NUM_FEATURES`），配合 `& 0x7f` 掩码在 `#![forbid(unsafe_code)]` 下
/// 静态消除对称树热循环内全部边界检查分支。
pub(crate) const FEAT_STRIDE: usize = 128;

/// 对单个原子内容块的 86 维特征计算温度标定后的 `(后验概率 p, 标定后 logit)`。
///
/// 零分支、零指针跳转、零边界检查：每棵深度 5 对称树的 5 次浮点比较完全独立，可由 CPU 乱序并行发射，
/// 完整驻留于 32 KiB L1 数据缓存；直接返回 `scaled` 供 Viterbi 复用，免去后续 `ln(p/(1-p))` 逆运算。
#[inline]
pub(crate) fn predict_posterior(feat: &[f32; FEAT_STRIDE]) -> (f32, f32) {
    let mut sum_q: i32 = 0;
    for t in &TREES {
        let b0 = usize::from(feat[(t.feat[0] & 0x7f) as usize] >= t.thresh[0]);
        let b1 = usize::from(feat[(t.feat[1] & 0x7f) as usize] >= t.thresh[1]);
        let b2 = usize::from(feat[(t.feat[2] & 0x7f) as usize] >= t.thresh[2]);
        let b3 = usize::from(feat[(t.feat[3] & 0x7f) as usize] >= t.thresh[3]);
        let b4 = usize::from(feat[(t.feat[4] & 0x7f) as usize] >= t.thresh[4]);
        let idx = (b0 << 4) | (b1 << 3) | (b2 << 2) | (b3 << 1) | b4;
        sum_q += i32::from(t.leaves[idx]);
    }
    let z = BASE_LOGIT + (sum_q as f32) * LEAF_INV_SCALE;
    let scaled = (z * INV_TEMP).clamp(-20.0, 20.0);
    (1.0 / (1.0 + (-scaled).exp()), scaled)
}

/// Lipton, Elkan, Naryanaswamy (ECML-PKDD 2014) 精确词加权期望 F1 最优阈值。
///
/// 对词权 $w_i$ 与校准后验 $p_i$，按 $p_i$ 降序寻找最优前缀 $S^* = \{i : p_i \ge \tau^*\}$，
/// 最大化期望 $F_1(S) = \frac{2 \sum_{i \in S} w_i p_i}{\sum_{i \in S} w_i + s \sum_{j} w_j p_j}$，
/// 并按最优性定理返回 $\tau^* = \frac{1}{2} F_1^*$。
pub(crate) fn bayes_f1_threshold(blocks: &[ScoredBlock], scale: f64) -> f64 {
    let n = blocks.len();
    if n == 0 {
        return 0.5;
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_unstable_by(|&a, &b| blocks[b].post.total_cmp(&blocks[a].post));
    let mut r_hat = 0.0f64;
    for b in blocks {
        r_hat += f64::from(b.words.max(1)) * f64::from(b.post);
    }
    r_hat *= scale;
    if r_hat <= 1e-9 {
        return 0.5;
    }
    let mut tp = 0.0f64;
    let mut pred_w = 0.0f64;
    let mut best_f1 = 0.0f64;
    for idx in order {
        let b = &blocks[idx];
        let w = f64::from(b.words.max(1));
        tp += w * f64::from(b.post);
        pred_w += w;
        let f1 = 2.0 * tp / (pred_w + r_hat + 1e-12);
        if f1 > best_f1 {
            best_f1 = f1;
        }
    }
    0.5 * best_f1
}

/// 对应 `p.clamp(1e-6, 1 - 1e-6)` 的精确 logit 截断上限（`ln((1 - 1e-6) / 1e-6)`）。
const MAX_UNARY_LOGIT: f64 = 13.815_510_557_964_274;

/// Web2Text (Vogels, Ganea, Eickhoff WSDM 2018) DOM-LCA 调制精确二态 Viterbi 解码。
///
/// 一元势：$\phi_i(1) = \operatorname{logit}(p_i) - \operatorname{logit}(\tau^*)$，$\phi_i(0) = 0$
/// （直接复用 `ScoredBlock::logit`，解码期零 `ln()`）。
/// 二元跳变罚项：$\psi(y_{i-1} \ne y_i) = \lambda_0 + \frac{\lambda_1}{1 + d_{\text{LCA}}(i-1, i)}$。
pub(crate) fn viterbi_dom_lca(blocks: &[ScoredBlock], tau: f64, lam0: f64, lam1: f64) -> Vec<bool> {
    let n = blocks.len();
    if n == 0 {
        return Vec::new();
    }
    let tau_c = tau.clamp(1e-4, 1.0 - 1e-4);
    let logit_tau = (tau_c / (1.0 - tau_c)).ln();
    let unary = |i: usize| -> f64 {
        f64::from(blocks[i].logit).clamp(-MAX_UNARY_LOGIT, MAX_UNARY_LOGIT) - logit_tau
    };

    let mut dp0 = 0.0f64;
    let mut dp1 = unary(0);
    let mut back = vec![0u8; n];

    for i in 1..n {
        let pen = lam0 + lam1 / (1.0 + f64::from(blocks[i].lca_dist_prev));
        let s00 = dp0;
        let s10 = dp1 - pen;
        let (ndp0, b0) = if s00 >= s10 { (s00, 0u8) } else { (s10, 1u8) };

        let u = unary(i);
        let s01 = dp0 - pen;
        let s11 = dp1;
        let (ndp1, b1) = if s11 >= s01 {
            (s11 + u, 1u8)
        } else {
            (s01 + u, 0u8)
        };
        dp0 = ndp0;
        dp1 = ndp1;
        back[i] = b0 | (b1 << 1);
    }

    let mut keep = vec![false; n];
    let mut cur = u8::from(dp1 >= dp0);
    keep[n - 1] = cur != 0;
    for i in (1..n).rev() {
        cur = (back[i] >> cur) & 1;
        keep[i - 1] = cur != 0;
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use yolowhtml_dom::Html;

    fn make_blocks(ps: &[f32], ws: &[u32], lcas: &[u16]) -> Vec<ScoredBlock> {
        let dom = Html::parse("<p>x</p>");
        let id = dom.root().id();
        ps.iter()
            .zip(ws)
            .zip(lcas)
            .map(|((&p, &w), &lca)| {
                let pc = p.clamp(1e-6, 1.0 - 1e-6);
                ScoredBlock {
                    owner: id,
                    words: w,
                    post: p,
                    logit: (pc / (1.0 - pc)).ln(),
                    lca_dist_prev: lca,
                    flags: 0,
                    rep_gid: u16::MAX,
                }
            })
            .collect()
    }

    #[test]
    fn bayes_threshold_adapts_to_document_certainty() {
        let sharp = make_blocks(
            &[0.98, 0.96, 0.95, 0.02, 0.01],
            &[40, 50, 30, 10, 10],
            &[0; 5],
        );
        let tau_sharp = bayes_f1_threshold(&sharp, 1.0);
        assert!(
            tau_sharp > 0.45 && tau_sharp <= 0.5,
            "tau_sharp={tau_sharp}"
        );

        let uncertain = make_blocks(&[0.45, 0.42, 0.40, 0.05], &[40, 40, 40, 20], &[0; 4]);
        let tau_unc = bayes_f1_threshold(&uncertain, 1.0);
        assert!(tau_unc < 0.35 && tau_unc > 0.15, "tau_unc={tau_unc}");
    }

    #[test]
    fn viterbi_smooths_close_siblings_but_cuts_distant_containers() {
        let close = make_blocks(&[0.92, 0.46, 0.91], &[20, 20, 20], &[0, 2, 2]);
        let kept_close = viterbi_dom_lca(&close, 0.5, 0.0, 1.2);
        assert_eq!(kept_close, vec![true, true, true]);

        let far = make_blocks(&[0.92, 0.46, 0.91], &[20, 20, 20], &[0, 14, 14]);
        let kept_far = viterbi_dom_lca(&far, 0.5, 0.0, 1.2);
        assert_eq!(kept_far, vec![true, false, true]);
    }

    #[test]
    fn predict_posterior_is_finite_and_bounded() {
        let zeros = [0.0f32; FEAT_STRIDE];
        let (p, logit) = predict_posterior(&zeros);
        assert!(p.is_finite() && p > 0.0 && p < 1.0, "p={p}");
        assert!(logit.is_finite(), "logit={logit}");
    }
}
