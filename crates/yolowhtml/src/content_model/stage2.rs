//! 第二阶段领域不变层级结构精修器（Stage-2 Residual Refiner）：
//! - Rauch–Tung–Striebel（1965）双向留一法 DOM-LCA 指数卡尔曼平滑（零 `exp()` 查表，紧/宽双尺度）；
//! - Empirical Bayes / James–Stein（Efron & Morris 1973）层级容器与模板组留一收缩池化
//!   （语义节 `section`、DEPTA 重复兄弟组、1-WL 子树同构模板组）；
//! - 领域不变正例质量占比（`sec_pos_mass_share` / `group_pos_mass_share`）与局部脉冲残差（`z - sec_loo_z` / `z - rts_mean`）；
//! - AVX2 8 块并行 SIMD 深度 4 对称树残差评估。

use super::features::{
    SB_CHROME_LANDMARK, SB_DEFAULT_SKIP, SB_HEADING, SB_IN_COMM, SB_IN_MAIN_ART, ScoredBlock,
};
use super::weights::{INV_TEMP, OblivTreeS2, S2_LEAF_INV_SCALE, TREES_S2};

/// 2 的幂对齐栈缓冲宽度（>= 28 维消息向量），配合 `& 0x1f` 掩码静态消除全部边界检查。
const S2_STRIDE: usize = 32;

/// 32 字节对齐的 8 块 Stage-2 转置消息微批（`32 × 8 × 4B = 1 KiB`）。
#[repr(C, align(32))]
struct Batch8S2 {
    cols: [[f32; 8]; S2_STRIDE],
}

/// 紧尺度 DOM-LCA 衰减查表：$\exp(-0.45 \cdot d), \; d \in [0, 31]$。
#[rustfmt::skip]
#[allow(clippy::excessive_precision)]
const DECAY_TIGHT: [f32; 32] = [
    1.00000000, 0.63762815, 0.40656966, 0.25924026, 0.16529889, 0.10539922, 0.06720551, 0.04285213,
    0.02732372, 0.01742237, 0.01110900, 0.00708341, 0.00451658, 0.00287990, 0.00183630, 0.00117088,
    0.00074659, 0.00047604, 0.00030354, 0.00019355, 0.00012341, 0.00007869, 0.00005017, 0.00003199,
    0.00002040, 0.00001301, 0.00000829, 0.00000529, 0.00000337, 0.00000215, 0.00000137, 0.00000087,
];

/// 宽尺度 DOM-LCA 衰减查表：$\exp(-0.14 \cdot d), \; d \in [0, 31]$。
#[rustfmt::skip]
#[allow(clippy::excessive_precision)]
const DECAY_BROAD: [f32; 32] = [
    1.00000000, 0.86935824, 0.75578374, 0.65704682, 0.57120906, 0.49658530, 0.43171052, 0.37531110,
    0.32627979, 0.28365403, 0.24659696, 0.21438110, 0.18637398, 0.16202575, 0.14085842, 0.12245643,
    0.10645851, 0.09255058, 0.08045961, 0.06994822, 0.06081006, 0.05286573, 0.04595926, 0.03995506,
    0.03473526, 0.03019738, 0.02625235, 0.02282269, 0.01984110, 0.01724902, 0.01499558, 0.01303653,
];

#[inline(always)]
fn eval_tree_s2(m: &[f32; S2_STRIDE], t: &OblivTreeS2) -> i32 {
    // SAFETY: `t.feat[k] & 0x1f < S2_STRIDE == 32`，`idx` 为 4 bit 恒在 `0..16 == t.leaves.len()`。
    unsafe {
        let b0 = usize::from(*m.get_unchecked((t.feat[0] & 0x1f) as usize) >= t.thresh[0]);
        let b1 = usize::from(*m.get_unchecked((t.feat[1] & 0x1f) as usize) >= t.thresh[1]);
        let b2 = usize::from(*m.get_unchecked((t.feat[2] & 0x1f) as usize) >= t.thresh[2]);
        let b3 = usize::from(*m.get_unchecked((t.feat[3] & 0x1f) as usize) >= t.thresh[3]);
        let idx = (b0 << 3) | (b1 << 2) | (b2 << 1) | b3;
        i32::from(*t.leaves.get_unchecked(idx))
    }
}

#[inline]
fn eval_residual(m: &[f32; S2_STRIDE]) -> f32 {
    let mut s0: i32 = 0;
    let mut s1: i32 = 0;
    let mut s2: i32 = 0;
    let mut s3: i32 = 0;
    let (chunks, rem) = TREES_S2.as_chunks::<4>();
    for c in chunks {
        s0 += eval_tree_s2(m, &c[0]);
        s1 += eval_tree_s2(m, &c[1]);
        s2 += eval_tree_s2(m, &c[2]);
        s3 += eval_tree_s2(m, &c[3]);
    }
    for t in rem {
        s0 += eval_tree_s2(m, t);
    }
    ((s0 + s1) + (s2 + s3)) as f32 * S2_LEAF_INV_SCALE
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn eval_batch8_s2_avx2(batch: &Batch8S2, trees: &[OblivTreeS2]) -> [i32; 8] {
    use std::arch::x86_64::*;

    #[repr(C, align(32))]
    struct Idx8([u32; 8]);

    let mut acc = [0i32; 8];
    let c8 = _mm256_set1_epi32(8);
    let c4 = _mm256_set1_epi32(4);
    let c2 = _mm256_set1_epi32(2);
    let c1 = _mm256_set1_epi32(1);
    let mut idx_buf = Idx8([0u32; 8]);

    for t in trees {
        // SAFETY: `Batch8S2` 32 字节对齐，`(t.feat[k] & 0x1f) < S2_STRIDE == 32`，`idx_buf` 元素恒 `< 16`。
        unsafe {
            let v0 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[0] & 0x1f) as usize)
                    .as_ptr(),
            );
            let v1 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[1] & 0x1f) as usize)
                    .as_ptr(),
            );
            let v2 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[2] & 0x1f) as usize)
                    .as_ptr(),
            );
            let v3 = _mm256_load_ps(
                batch
                    .cols
                    .get_unchecked((t.feat[3] & 0x1f) as usize)
                    .as_ptr(),
            );

            let m0 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v0, _mm256_set1_ps(t.thresh[0]), _CMP_GE_OQ)),
                c8,
            );
            let m1 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v1, _mm256_set1_ps(t.thresh[1]), _CMP_GE_OQ)),
                c4,
            );
            let m2 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v2, _mm256_set1_ps(t.thresh[2]), _CMP_GE_OQ)),
                c2,
            );
            let m3 = _mm256_and_si256(
                _mm256_castps_si256(_mm256_cmp_ps(v3, _mm256_set1_ps(t.thresh[3]), _CMP_GE_OQ)),
                c1,
            );
            let idx = _mm256_or_si256(_mm256_or_si256(m0, m1), _mm256_or_si256(m2, m3));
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

fn eval_residual_batch8(batch: &Batch8S2) -> [f32; 8] {
    let sums: [i32; 8] = {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: runtime check confirmed AVX2 support.
                unsafe { eval_batch8_s2_avx2(batch, &TREES_S2) }
            } else {
                let mut acc = [0i32; 8];
                for t in &TREES_S2 {
                    let f0 = &batch.cols[(t.feat[0] & 0x1f) as usize];
                    let f1 = &batch.cols[(t.feat[1] & 0x1f) as usize];
                    let f2 = &batch.cols[(t.feat[2] & 0x1f) as usize];
                    let f3 = &batch.cols[(t.feat[3] & 0x1f) as usize];
                    for k in 0..8 {
                        let idx = (usize::from(f0[k] >= t.thresh[0]) << 3)
                            | (usize::from(f1[k] >= t.thresh[1]) << 2)
                            | (usize::from(f2[k] >= t.thresh[2]) << 1)
                            | usize::from(f3[k] >= t.thresh[3]);
                        acc[k] += i32::from(t.leaves[idx]);
                    }
                }
                acc
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let mut acc = [0i32; 8];
            for t in &TREES_S2 {
                let f0 = &batch.cols[(t.feat[0] & 0x1f) as usize];
                let f1 = &batch.cols[(t.feat[1] & 0x1f) as usize];
                let f2 = &batch.cols[(t.feat[2] & 0x1f) as usize];
                let f3 = &batch.cols[(t.feat[3] & 0x1f) as usize];
                for k in 0..8 {
                    let idx = (usize::from(f0[k] >= t.thresh[0]) << 3)
                        | (usize::from(f1[k] >= t.thresh[1]) << 2)
                        | (usize::from(f2[k] >= t.thresh[2]) << 1)
                        | usize::from(f3[k] >= t.thresh[3]);
                    acc[k] += i32::from(t.leaves[idx]);
                }
            }
            acc
        }
    };
    let mut out = [0.0f32; 8];
    for k in 0..8 {
        out[k] = sums[k] as f32 * S2_LEAF_INV_SCALE;
    }
    out
}

/// 就地完成 Stage-2 28 维领域不变层级消息传递、残差精修与温度标定，写回每块的 `(post, logit)`。
pub(crate) fn refine(blocks: &mut [ScoredBlock]) {
    let n = blocks.len();
    if n == 0 {
        return;
    }

    // 1. 页级聚合统计与分组尺寸扫描（单遍 O(N)）
    let mut rts = vec![[0.0f32; 6]; n];
    let mut sum_w = 0.0f64;
    let mut sum_wz = 0.0f64;
    let mut sum_wp = 0.0f64;
    let mut sum_pos_w = 0.0f64;
    let mut n_sec = 0usize;
    let mut n_rep = 0usize;
    let mut n_wl = 0usize;

    for (i, b) in blocks.iter().enumerate() {
        let z = b.logit.clamp(-12.0, 12.0);
        let wf = f64::from(b.words.max(1));
        rts[i][0] = z;
        rts[i][1] = (wf as f32).sqrt();
        sum_w += wf;
        sum_wz += wf * f64::from(z);
        let exp_pos_w = wf * f64::from(b.post);
        sum_wp += exp_pos_w;
        sum_pos_w += exp_pos_w;
        let ss = b.sec_slot as usize + 1;
        if ss > n_sec {
            n_sec = ss;
        }
        if b.rep_gid != u16::MAX {
            let rg = usize::from(b.rep_gid) + 1;
            if rg > n_rep {
                n_rep = rg;
            }
        }
        if b.wl_gid != u16::MAX {
            let wg = usize::from(b.wl_gid) + 1;
            if wg > n_wl {
                n_wl = wg;
            }
        }
    }
    let inv_sum_w = (1.0 / sum_w.max(1e-9)) as f32;
    let inv_sum_pos_w = (1.0 / sum_pos_w.max(1.0)) as f32;
    let page_mean_z = (sum_wz / sum_w.max(1e-9)) as f32;
    let page_mean_p = (sum_wp / sum_w.max(1e-9)) as f32;

    // 2. 双向留一法 RTS Tree-LCA 指数平滑（零 exp() 查表）
    let (mut num_t, mut den_t, mut num_b, mut den_b) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for i in 0..n {
        if i > 0 {
            let d = usize::from(blocks[i].lca_dist_prev).min(31);
            let dt = DECAY_TIGHT[d];
            let db = DECAY_BROAD[d];
            num_t *= dt;
            den_t *= dt;
            num_b *= db;
            den_b *= db;
        }
        rts[i][2] = (num_t + 2.0 * page_mean_z) / (den_t + 2.0);
        rts[i][3] = (num_b + 2.0 * page_mean_z) / (den_b + 2.0);
        let zi = rts[i][0];
        let wi = rts[i][1];
        num_t += wi * zi;
        den_t += wi;
        num_b += wi * zi;
        den_b += wi;
    }

    num_t = 0.0;
    den_t = 0.0;
    num_b = 0.0;
    den_b = 0.0;
    for i in (0..n).rev() {
        if i + 1 < n {
            let d = usize::from(blocks[i + 1].lca_dist_prev).min(31);
            let dt = DECAY_TIGHT[d];
            let db = DECAY_BROAD[d];
            num_t *= dt;
            den_t *= dt;
            num_b *= db;
            den_b *= db;
        }
        rts[i][4] = (num_t + 2.0 * page_mean_z) / (den_t + 2.0);
        rts[i][5] = (num_b + 2.0 * page_mean_z) / (den_b + 2.0);
        let zi = rts[i][0];
        let wi = rts[i][1];
        num_t += wi * zi;
        den_t += wi;
        num_b += wi * zi;
        den_b += wi;
    }

    // 3. 层级 Empirical Bayes / James-Stein 留一收缩池化（记录 [w, wz, pos_w]）
    let mut sec_acc = vec![[0.0f32; 3]; n_sec];
    let mut rep_acc = vec![[0.0f32; 3]; n_rep];
    let mut wl_acc = vec![[0.0f32; 3]; n_wl];

    for (i, b) in blocks.iter().enumerate() {
        let wf = b.words.max(1) as f32;
        let z = rts[i][0];
        let wz = wf * z;
        // Rao–Blackwell 平滑期望正例词质量 E[w_i Y_i | x] = w_i p_i（消除 p >= 0.5 硬阈值悬崖）
        let pw = wf * b.post;
        let sa = &mut sec_acc[b.sec_slot as usize];
        sa[0] += wf;
        sa[1] += wz;
        sa[2] += pw;
        if b.rep_gid != u16::MAX {
            let ra = &mut rep_acc[usize::from(b.rep_gid)];
            ra[0] += wf;
            ra[1] += wz;
            ra[2] += pw;
        }
        if b.wl_gid != u16::MAX {
            let wa = &mut wl_acc[usize::from(b.wl_gid)];
            wa[0] += wf;
            wa[1] += wz;
            wa[2] += pw;
        }
    }

    let build_msg = |i: usize, b: ScoredBlock, next_lca: u16| -> [f32; 28] {
        let wf = b.words.max(1) as f32;
        let z = rts[i][0];
        let wz = wf * z;

        let sa = sec_acc[b.sec_slot as usize];
        let rem_sw = (sa[0] - wf).max(0.0);
        let sec_loo_z = ((sa[1] - wz) + 10.0 * page_mean_z) / (rem_sw + 10.0);
        let own_pw = wf * b.post;
        let sec_pos_loo = ((sa[2] - own_pw) + 5.0 * page_mean_p) / (rem_sw + 5.0);
        let sec_pos_mass_share = (sa[2] * inv_sum_pos_w).min(1.0);
        let sec_word_share = (sa[0] * inv_sum_w).min(1.0);

        let (rep_loo_z, rep_pos_share) = if b.rep_gid != u16::MAX {
            let ra = rep_acc[usize::from(b.rep_gid)];
            let rem_rw = (ra[0] - wf).max(0.0);
            (
                ((ra[1] - wz) + 10.0 * page_mean_z) / (rem_rw + 10.0),
                (ra[2] * inv_sum_pos_w).min(1.0),
            )
        } else {
            (page_mean_z, 0.0)
        };

        let (wl_loo_z, wl_pos_share) = if b.wl_gid != u16::MAX {
            let wa = wl_acc[usize::from(b.wl_gid)];
            let rem_ww = (wa[0] - wf).max(0.0);
            (
                ((wa[1] - wz) + 10.0 * page_mean_z) / (rem_ww + 10.0),
                (wa[2] * inv_sum_pos_w).min(1.0),
            )
        } else {
            (page_mean_z, 0.0)
        };

        let diff_prev = if i > 0 { z - rts[i - 1][0] } else { 0.0 };
        let diff_next = if i + 1 < n { z - rts[i + 1][0] } else { 0.0 };
        let lca_p = if i > 0 {
            f32::from(b.lca_dist_prev)
        } else {
            32.0
        };
        let lca_n = f32::from(next_lca);
        let fwd_t = rts[i][2];
        let fwd_b = rts[i][3];
        let bwd_t = rts[i][4];
        let bwd_b = rts[i][5];
        let rts_mid = 0.5 * (fwd_t + bwd_t);

        [
            z,
            b.post,
            wf,
            b.link_dens,
            f32::from(b.flags & SB_HEADING != 0),
            b.anchor_overlap,
            fwd_t,
            bwd_t,
            rts_mid,
            bwd_t - fwd_t,
            fwd_b,
            bwd_b,
            sec_loo_z,
            sec_pos_loo,
            rep_loo_z,
            wl_loo_z,
            sec_pos_mass_share,
            lca_p.min(lca_n),
            diff_prev,
            diff_next,
            rep_pos_share.max(wl_pos_share),
            f32::from(b.flags & SB_CHROME_LANDMARK != 0),
            f32::from(b.flags & SB_DEFAULT_SKIP != 0),
            f32::from(b.flags & SB_IN_MAIN_ART != 0),
            z - sec_loo_z,
            z - rts_mid,
            f32::from(b.flags & SB_IN_COMM != 0),
            sec_word_share,
        ]
    };

    // 4. 8 块并行 AVX2 微批评估深度 4 残差对称树并写回温度标定后验
    let mut batch = Batch8S2 {
        cols: [[0.0f32; 8]; S2_STRIDE],
    };
    let mut i = 0usize;
    while i + 8 <= n {
        for lane in 0..8 {
            let idx = i + lane;
            let next_lca = if idx + 1 < n {
                blocks[idx + 1].lca_dist_prev
            } else {
                32
            };
            let msg = build_msg(idx, blocks[idx], next_lca);
            for (col, &val) in batch.cols.iter_mut().zip(msg.iter()) {
                col[lane] = val;
            }
        }
        let deltas = eval_residual_batch8(&batch);
        for (lane, &delta) in deltas.iter().enumerate() {
            let idx = i + lane;
            let z2_scaled = ((blocks[idx].logit + delta) * INV_TEMP).clamp(-12.0, 12.0);
            blocks[idx].logit = z2_scaled;
            blocks[idx].post = 1.0 / (1.0 + (-z2_scaled).exp());
        }
        i += 8;
    }

    let mut m = [0.0f32; S2_STRIDE];
    while i < n {
        let next_lca = if i + 1 < n {
            blocks[i + 1].lca_dist_prev
        } else {
            32
        };
        m[..28].copy_from_slice(&build_msg(i, blocks[i], next_lca));
        let delta = eval_residual(&m);
        let z2_scaled = ((blocks[i].logit + delta) * INV_TEMP).clamp(-12.0, 12.0);
        blocks[i].logit = z2_scaled;
        blocks[i].post = 1.0 / (1.0 + (-z2_scaled).exp());
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_residual_batch8_matches_scalar_bit_exact() {
        let mut batch = Batch8S2 {
            cols: [[0.0f32; 8]; S2_STRIDE],
        };
        let mut scalars = [[0.0f32; S2_STRIDE]; 8];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for (lane, row) in scalars.iter_mut().enumerate() {
            for (f, slot) in row.iter_mut().enumerate().take(28) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let v = ((seed >> 33) as f32 / (u32::MAX as f32)) * 8.0 - 4.0;
                batch.cols[f][lane] = v;
                *slot = v;
            }
        }
        let got = eval_residual_batch8(&batch);
        for lane in 0..8 {
            let exp = eval_residual(&scalars[lane]);
            assert_eq!(
                got[lane].to_bits(),
                exp.to_bits(),
                "lane {lane}: batch8={} != scalar={}",
                got[lane],
                exp
            );
        }
    }
}
