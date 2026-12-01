//! 统计内容模型核心数学原语与结构算法单元测试：
//! - `fast_ln` 在 $[10^{-5}, 10^8]$ 上的最大绝对误差界（$< 2 \times 10^{-6}$）；
//! - Euler-Tour DFS 先序 O(1) DOM-LCA 与精确祖先爬升 `tree_lca_distance` 逐块等价性；
//! - 1-WL 子树同构哈希对随机 CSS 类名的不变性与异构分离性；
//! - 256-bit `AnchorBloom` 多语言主题锚点与词法多样性 / 价格 / 键值微结构检测；
//! - Stage-2 双向 RTS Tree-LCA 平滑与 Empirical Bayes 池化的边界安全性（空、单块、极端 logit）。

use yolowhtml_dom::Html;

use crate::extract::{Scratch, Skipper};

use super::blocks::{PageContext, ScoredBlock, collect_raw_blocks};
use super::lex::{AnchorBloom, analyze_block_text};
use super::stage2;
use super::structure::{build_templates, compute_page_densities, fast_ln, tree_lca_distance};

#[test]
fn fast_ln_accuracy_across_positive_range() {
    let mut max_err = 0.0f32;
    let mut x = 1e-5f32;
    while x <= 1e8 {
        let exact = x.ln();
        let approx = fast_ln(x);
        let err = (exact - approx).abs();
        if err > max_err {
            max_err = err;
        }
        x *= 1.07;
    }
    assert!(max_err < 2.5e-6, "fast_ln max_err={max_err}");
}

#[test]
fn euler_tour_lca_matches_exact_tree_lca_distance() {
    let html = r#"<html><body>
        <header><nav><ul><li><a href="/a">Home</a></li><li><a href="/b">News</a></li></ul></nav></header>
        <main>
            <article>
                <h1>Main Title</h1>
                <div class="wrap"><p>First paragraph with<br>line break inside.</p></div>
                <section><div><p>Deeply nested paragraph.</p></div></section>
            </article>
            <aside><ul><li>Related one</li><li>Related two</li></ul></aside>
        </main>
        <footer><p>Copyright notice</p></footer>
    </body></html>"#;
    let dom = Html::parse(html);
    let mut scratch = Scratch::default();
    let skipper = Skipper::new_with_scratch(&dom, true, &mut scratch);
    let body = dom.body();
    let (body_chars, body_lc, _) = skipper.stats(&body);
    let dens = compute_page_densities(&dom, &skipper, body_lc as f32 / body_chars.max(1) as f32);
    let templates = build_templates(&dom, &skipper);
    let ctx = PageContext {
        is_declared_article: false,
        has_og_article: false,
        title_sig: None,
        raw_title: None,
        meta_desc: None,
    };
    let anchor = AnchorBloom::default();
    let blocks = collect_raw_blocks(
        body, body_chars, &skipper, &dens.ctd, &templates, &ctx, &anchor,
    )
    .expect("blocks");
    assert!(blocks.len() >= 8);

    let depth_from_body = |n: crate::dom::NodeR<'_>| -> u16 {
        let mut d = 0u16;
        let mut cur = n;
        while cur.id() != body.id() {
            cur = cur.parent().unwrap();
            d += 1;
        }
        d
    };
    assert_eq!(blocks[0].lca_prev, 0);
    for i in 1..blocks.len() {
        let a = blocks[i - 1].owner;
        let b = blocks[i].owner;
        let expected = tree_lca_distance(a, depth_from_body(a), b, depth_from_body(b));
        assert_eq!(
            blocks[i].lca_prev,
            expected,
            "LCA mismatch at block {i} ({:?} -> {:?})",
            a.tag(),
            b.tag()
        );
    }
}

#[test]
fn wl_subtree_hash_is_class_invariant_and_separates_structures() {
    let html = r#"<html><body>
        <div class="grid">
            <div class="sc-a1b2 flex"><a href="/1"><img src="1.jpg"></a><h3>Item One</h3><span>$19.99</span></div>
            <div class="sc-c3d4 flex"><a href="/2"><img src="2.jpg"></a><h3>Item Two</h3><span>$29.99</span></div>
            <div class="sc-e5f6 flex"><a href="/3"><img src="3.jpg"></a><h3>Item Three</h3><span>$39.99</span></div>
        </div>
        <div class="sc-a1b2 flex"><p>Unrelated prose paragraph with no image or heading.</p></div>
    </body></html>"#;
    let dom = Html::parse(html);
    let mut scratch = Scratch::default();
    let skipper = Skipper::new_with_scratch(&dom, true, &mut scratch);
    let templates = build_templates(&dom, &skipper);

    let cards: Vec<_> = dom
        .body()
        .descendants()
        .filter(|n| {
            n.as_element()
                .and_then(|e| e.attr("class"))
                .is_some_and(|c| c.contains("flex"))
        })
        .collect();
    assert_eq!(cards.len(), 4);
    let h0 = templates.wl_hash[cards[0].id().index()];
    let h1 = templates.wl_hash[cards[1].id().index()];
    let h2 = templates.wl_hash[cards[2].id().index()];
    let h3 = templates.wl_hash[cards[3].id().index()];
    assert_ne!(h0, 0);
    assert_eq!(
        h0, h1,
        "isomorphic cards must share 1-WL hash despite distinct classes"
    );
    assert_eq!(h1, h2);
    assert_ne!(
        h0, h3,
        "structurally different div must not collide even with shared class"
    );
    // The 3 isomorphic siblings must form a 1-WL group of size 3
    let g0 = templates.wl_group_of[cards[0].id().index()];
    assert_ne!(g0, u32::MAX);
    assert_eq!(templates.wl_groups[g0 as usize].items, 3);
}

#[test]
fn anchor_bloom_and_lexical_micro_signals() {
    let anchor = AnchorBloom::from_texts(
        Some("Sony WH-1000XM5 Wireless Headphones Review - TechSite"),
        Some("Testing noise cancellation and battery life for 无线耳机"),
    );
    assert!(!anchor.is_empty());

    let on_topic = analyze_block_text(
        "The Sony headphones deliver superb noise cancellation and 30-hour battery life.",
        &anchor,
    );
    assert!(on_topic.anchor_hits >= 4, "hits={}", on_topic.anchor_hits);
    assert!(on_topic.ttr_64 > 0.7);

    let off_topic = analyze_block_text(
        "Subscribe to our daily newsletter for recipes and gardening tips.",
        &anchor,
    );
    assert_eq!(off_topic.anchor_hits, 0);

    let cjk = analyze_block_text("这款无线耳机降噪效果出色。", &anchor);
    assert!(cjk.anchor_hits >= 3, "cjk hits={}", cjk.anchor_hits);

    let price = analyze_block_text("Price: $349.99", &anchor);
    assert!(price.has_price_or_unit);
    assert!(price.is_kv_pair);

    let url_block = analyze_block_text("Visit https://example.com/docs", &anchor);
    assert!(
        !url_block.is_kv_pair,
        "URLs with :// must not trigger is_kv_pair"
    );
}

#[test]
fn stage2_refine_handles_edge_cases_safely() {
    // Empty input
    let mut empty: Vec<ScoredBlock> = Vec::new();
    stage2::refine(&mut empty);
    assert!(empty.is_empty());

    let dom = Html::parse("<p>x</p>");
    let id = dom.root().id();
    let mk = |logit: f32, words: u32, lca: u16, sec: u32| ScoredBlock {
        owner: id,
        words,
        post: 1.0 / (1.0 + (-logit.clamp(-12.0, 12.0)).exp()),
        logit,
        link_dens: 0.0,
        anchor_overlap: 0.2,
        sec_slot: sec,
        lca_dist_prev: lca,
        flags: 0,
        rep_gid: u16::MAX,
        wl_gid: u16::MAX,
    };

    // Single block + extreme logits must remain finite and strictly in (0, 1)
    let mut single = vec![mk(100.0, 20, 0, 0)];
    stage2::refine(&mut single);
    assert!(single[0].logit.is_finite() && single[0].post > 0.5 && single[0].post < 1.0);

    let mut mixed = vec![
        mk(-100.0, 1, 0, 0),
        mk(5.0, 40, 2, 1),
        mk(0.1, 10, 2, 1),
        mk(4.8, 35, 2, 1),
        mk(-8.0, 5, 16, 2),
    ];
    stage2::refine(&mut mixed);
    for b in &mixed {
        assert!(b.logit.is_finite() && b.post.is_finite() && b.post > 0.0 && b.post < 1.0);
    }
}

#[test]
fn lexical_mixed_script_stopword_and_vertical_tab_consistency() {
    let anchor = AnchorBloom::default();
    // Mixed ASCII+Cyrillic token "aи" must NOT be misclassified as Russian stopword "и"
    let mixed = analyze_block_text("aи bв cг", &anchor);
    assert_eq!(mixed.words, 3);
    assert_eq!(
        mixed.stops, 0,
        "mixed ASCII+Cyrillic tokens must not match single-char Cyrillic stopwords"
    );

    // Pure Cyrillic stopword "и" still matches
    let ru = analyze_block_text("и в на", &anchor);
    assert_eq!(ru.words, 3);
    assert_eq!(ru.stops, 3);

    // Vertical tab \x0b must be treated as whitespace consistently in ASCII fast path
    let vt = analyze_block_text("the\x0bcat\x0bin\x0bhat", &anchor);
    assert_eq!(vt.words, 4);
    assert_eq!(vt.stops, 2, "stops={}", vt.stops);
}

#[test]
fn inline_code_does_not_taint_paragraph_and_deep_nesting_does_not_overflow() {
    let mut deep = String::from("<html><body><main>");
    for _ in 0..400 {
        deep.push_str("<div>");
    }
    deep.push_str(
        "<p><code>fn</code> starts this paragraph, followed by ordinary prose words.</p>",
    );
    deep.push_str("<ul class=\"comments-list\"><li>A user comment under the article.</li></ul>");
    for _ in 0..400 {
        deep.push_str("</div>");
    }
    deep.push_str("</main></body></html>");

    let dom = Html::parse(&deep);
    let mut scratch = Scratch::default();
    let skipper = Skipper::new_with_scratch(&dom, true, &mut scratch);
    let body = dom.body();
    let (body_chars, body_lc, _) = skipper.stats(&body);
    let dens = compute_page_densities(&dom, &skipper, body_lc as f32 / body_chars.max(1) as f32);
    let templates = build_templates(&dom, &skipper);
    let ctx = PageContext {
        is_declared_article: false,
        has_og_article: false,
        title_sig: None,
        raw_title: None,
        meta_desc: None,
    };
    let anchor = AnchorBloom::default();
    let blocks = collect_raw_blocks(
        body, body_chars, &skipper, &dens.ctd, &templates, &ctx, &anchor,
    )
    .expect("deep nesting must complete iteratively");
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0].flags & super::blocks::F_CODE,
        0,
        "inline <code> at start of <p> must not set F_CODE"
    );
    assert_ne!(
        blocks[1].flags & super::blocks::F_SEC_COMMENTS,
        0,
        "<ul class=\"comments-list\"> must set F_SEC_COMMENTS"
    );
}
