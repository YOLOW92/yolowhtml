//! L1 缓存驻留零分支对称决策树推理（CatBoost Oblivious Trees, Prokhorenkova et al. NeurIPS 2018）+
//! AVX2 8 块并行 SIMD 批处理推理 + 精确贝叶斯 F1 最优阈值（Lipton et al. ECML-PKDD 2014）+
//! Web2Text DOM-LCA 二元势精确二态 Viterbi 解码（Vogels et al. WSDM 2018）。

use super::features::ScoredBlock;
use super::weights::{BASE_LOGIT, LEAF_INV_SCALE, OblivTree, TREES};

/// 2 的幂对齐栈缓冲宽度（>= `NUM_FEATURES`），配合 `& 0x7f` 掩码静态消除对称树热循环边界检查。
pub(crate) const FEAT_STRIDE: usize = 128;

/// 32 字节对齐的 8 块转置特征微批（`128 × 8 × 4B = 4 KiB`，完整驻留 32 KiB L1D 缓存）。
#[repr(C, align(32))]
pub(crate) struct Batch8 {
    pub cols: [[f32; 8]; FEAT_STRIDE],
}

impl Batch8 {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            cols: [[0.0f32; 8]; FEAT_STRIDE],
        }
    }
}

#[inline(always)]
fn eval_tree_scalar(feat: &[f32; FEAT_STRIDE], t: &OblivTree) -> i32 {
    // SAFETY: `t.feat[k] & 0x7f` 恒在 `0..128 == FEAT_STRIDE`，`idx` 为 5 bit 恒在 `0..32 == t.leaves.len()`。
    unsafe {
        let b0 = usize::from(*feat.get_unchecked((t.feat[0] & 0x7f) as usize) >= t.thresh[0]);
        let b1 = usize::from(*feat.get_unchecked((t.feat[1] & 0x7f) as usize) >= t.thresh[1]);
        let b2 = usize::from(*feat.get_unchecked((t.feat[2] & 0x7f) as usize) >= t.thresh[2]);
        let b3 = usize::from(*feat.get_unchecked((t.feat[3] & 0x7f) as usize) >= t.thresh[3]);
        let b4 = usize::from(*feat.get_unchecked((t.feat[4] & 0x7f) as usize) >= t.thresh[4]);
        let idx = (b0 << 4) | (b1 << 3) | (b2 << 2) | (b3 << 1) | b4;
        i32::from(*t.leaves.get_unchecked(idx))
    }
}

/// 对单个原子内容块计算 Stage-1 `(后验概率 p1, 原始 logit z1)`（4 路 ILP 展开）。
#[inline]
pub(crate) fn predict_posterior(feat: &[f32; FEAT_STRIDE]) -> (f32, f32) {
    let mut s0: i32 = 0;
    let mut s1: i32 = 0;
    let mut s2: i32 = 0;
    let mut s3: i32 = 0;
    let (chunks, rem) = TREES.as_chunks::<4>();
    for c in chunks {
        s0 += eval_tree_scalar(feat, &c[0]);
        s1 += eval_tree_scalar(feat, &c[1]);
        s2 += eval_tree_scalar(feat, &c[2]);
        s3 += eval_tree_scalar(feat, &c[3]);
    }
    for t in rem {
        s0 += eval_tree_scalar(feat, t);
    }
    let sum_q = (s0 + s1) + (s2 + s3);
    let z = BASE_LOGIT + (sum_q as f32) * LEAF_INV_SCALE;
    let zc = z.clamp(-12.0, 12.0);
    (1.0 / (1.0 + (-zc).exp()), z)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn eval_batch8_avx2(batch: &Batch8, trees: &[OblivTree]) -> [i32; 8] {
    use std::arch::x86_64::*;

    #[repr(C, align(32))]
    struct Idx8([u32; 8]);

    let mut acc = [0i32; 8];
    let c16 = _mm256_set1_epi32(16);
    let c8 = _mm256_set1_epi32(8);
    let c4 = _mm256_set1_epi32(4);
    let c2 = _mm256_set1_epi32(2);
    let c1 = _mm256_set1_epi32(1);
    let mut idx_buf = Idx8([0u32; 8]);

    for t in trees {
        // SAFETY: `Batch8` 32 字节对齐，`(t.feat[k] & 0x7f) < FEAT_STRIDE == 128`，
        // 每棵树仅加载一次供 8 个块共用；`_CMP_GE_OQ` 与 Rust `f32 >= f32` 逐 bit 等价。
        unsafe {
            let v0 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[0] & 0x7f) as usize)
                    .as_ptr(),
            );
            let v1 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[1] & 0x7f) as usize)
                    .as_ptr(),
            );
            let v2 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[2] & 0x7f) as usize)
                    .as_ptr(),
            );
            let v3 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[3] & 0x7f) as usize)
                    .as_ptr(),
            );
            let v4 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[4] & 0x7f) as usize)
                    .as_ptr(),
            );

            let m0 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v0, _mm256_set1_ps(t.thresh[0]), _CMP_GE_OQ)),
                c16,
            );
            let m1 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v1, _mm256_set1_ps(t.thresh[1]), _CMP_GE_OQ)),
                c8,
            );
            let m2 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v2, _mm256_set1_ps(t.thresh[2]), _CMP_GE_OQ)),
                c4,
            );
            let m3 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v3, _mm256_set1_ps(t.thresh[3]), _CMP_GE_OQ)),
                c2,
            );
            let m4 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v4, _mm256_set1_ps(t.thresh[4]), _CMP_GE_OQ)),
                c1,
            );
            let idx = _mm256_or_si256(
                _mm256_or_si256(_mm256_or_si256(m0, m1), _mm256_or_si256(m2, m3)),
                m4,
            );
            _mm256_store_si256(idx_buf.0.as_mut_ptr().cast::<__m256i>(), idx);

            let lv = &t.leaves;
            acc[0] += i32::from(*lv.get_unchecked(idx_buf.0[0] as usize));
            acc[1] += i32::from(*lv.get_unchecked(idx_buf.0[1] as usize));
            acc[2] += i32::from(*lv.get_unchecked(idx_buf.0[2] as usize));
            acc[3] += i32::from(*lv.get_unchecked(idx_buf.0[3] as usize));
            acc[4] += i32::from(*lv.get_unchecked(idx_buf.0[4] as usize));
            acc[5] += i32::from(*lv.get_unchecked(idx_buf.0[5] as usize));
            acc[6] += i32::from(*lv.get_unchecked(idx_buf.0[6] as usize));
            acc[7] += i32::from(*lv.get_unchecked(idx_buf.0[7] as usize));
        }
    }
    acc
}

/// 8 块并行 Stage-1 推理：在 AVX2 平台上每棵树仅加载一次即可同时完成 8 块的 5 级特征比较。
#[inline]
pub(crate) fn predict_posterior_batch8(batch: &Batch8) -> [(f32, f32); 8] {
    let sums: [i32; 8] = {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: runtime check verified AVX2 support.
                unsafe { eval_batch8_avx2(batch, &TREES) }
            } else {
                eval_batch8_scalar(batch, &TREES)
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            eval_batch8_scalar(batch, &TREES)
        }
    };
    let mut out = [(0.0f32, 0.0f32); 8];
    for k in 0..8 {
        let z = BASE_LOGIT + (sums[k] as f32) * LEAF_INV_SCALE;
        let zc = z.clamp(-12.0, 12.0);
        out[k] = (1.0 / (1.0 + (-zc).exp()), z);
    }
    out
}

fn eval_batch8_scalar(batch: &Batch8, trees: &[OblivTree]) -> [i32; 8] {
    let mut acc = [0i32; 8];
    for t in trees {
        let f0 = &batch.cols[(t.feat[0] & 0x7f) as usize];
        let f1 = &batch.cols[(t.feat[1] & 0x7f) as usize];
        let f2 = &batch.cols[(t.feat[2] & 0x7f) as usize];
        let f3 = &batch.cols[(t.feat[3] & 0x7f) as usize];
        let f4 = &batch.cols[(t.feat[4] & 0x7f) as usize];
        for k in 0..8 {
            let idx = (usize::from(f0[k] >= t.thresh[0]) << 4)
                | (usize::from(f1[k] >= t.thresh[1]) << 3)
                | (usize::from(f2[k] >= t.thresh[2]) << 2)
                | (usize::from(f3[k] >= t.thresh[3]) << 1)
                | usize::from(f4[k] >= t.thresh[4]);
            acc[k] += i32::from(t.leaves[idx]);
        }
    }
    acc
}

/// Lipton, Elkan, Naryanaswamy (ECML-PKDD 2014) 精确词加权期望 F1 最优阈值。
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
                    link_dens: 0.0,
                    anchor_overlap: 0.0,
                    sec_slot: 0,
                    lca_dist_prev: lca,
                    flags: 0,
                    rep_gid: u16::MAX,
                    wl_gid: u16::MAX,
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
    fn predict_posterior_batch8_matches_scalar_bit_exact() {
        let mut batch = Batch8::new();
        let mut rows = [[0.0f32; FEAT_STRIDE]; 8];
        for (lane, row) in rows.iter_mut().enumerate() {
            for (f, slot) in row.iter_mut().enumerate() {
                let v = ((lane * 37 + f * 13) % 97) as f32 * 0.03 - 0.5;
                *slot = v;
                batch.cols[f][lane] = v;
            }
        }
        // 包含边界值（0.0, -0.0, +inf, -inf, NaN）
        rows[7][0] = f32::NAN;
        batch.cols[0][7] = f32::NAN;
        rows[6][1] = f32::INFINITY;
        batch.cols[1][6] = f32::INFINITY;
        let b_res = predict_posterior_batch8(&batch);
        for lane in 0..8 {
            let s_res = predict_posterior(&rows[lane]);
            assert_eq!(b_res[lane].0.to_bits(), s_res.0.to_bits(), "p lane {lane}");
            assert_eq!(b_res[lane].1.to_bits(), s_res.1.to_bits(), "z lane {lane}");
        }
    }

    #[test]
    fn predict_posterior_is_finite_and_bounded() {
        let zeros = [0.0f32; FEAT_STRIDE];
        let (p, logit) = predict_posterior(&zeros);
        assert!(p.is_finite() && p > 0.0 && p < 1.0, "p={p}");
        assert!(logit.is_finite(), "logit={logit}");
    }
}
