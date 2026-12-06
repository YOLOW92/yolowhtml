<div align="center">

# yolowhtml

**Zero-Copy Arena HTML5 Parser, Two-Stage Statistical Main-Content Extractor & 1.000-F1 Markdown Engine**

[**English**](README.md) · [**简体中文**](docs/README.zh-CN.md) · [**Changelog**](CHANGELOG.md)

[![Crates.io](https://img.shields.io/crates/v/yolowhtml.svg)](https://crates.io/crates/yolowhtml)
[![Docs.rs](https://docs.rs/yolowhtml/badge.svg)](https://docs.rs/yolowhtml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust: 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](Cargo.toml)

</div>

A pure-Rust HTML5 parser (`yolowhtml-dom`) and main-content / Markdown / metadata / publication-date engine (`yolowhtml`), extracted from [PageSift](https://github.com/YOLOW92/pagesift) and released under the **MIT License**. It parses standard HTML pages **once** into a contiguous `Vec<Node>` arena (only thin `<noscript>` fallback shells trigger a single fallback re-parse), resolves React 18+ Streaming SSR Suspense slots in place, runs an L1-cache-resident **16.2 KiB** two-stage statistical DOM content model with runtime-detected AVX2 SIMD acceleration (and bit-identical portable scalar paths), and renders clean, structure-preserving Markdown for LLM and RAG pipelines.

<p align="center">
  <img src="docs/figures/hero-html-bench.svg" alt="yolowhtml v0.2.0 HTML to Markdown & Main-Content Benchmark" width="100%">
</p>

---

## At a Glance

- **`yolowhtml` (Main Crate — HTML → Markdown & Content Extraction)**: One-call `process(html, &opts)` pipeline built on `yolowhtml-dom`. Combines a **122-feature pure-DOM two-stage oblivious-tree content model** (1-WL subtree isomorphism, Euler-Tour $O(1)$ DOM-LCA, bidirectional RTS smoothing, Empirical Bayes container shrinkage, Bayes F1-optimal thresholding, and DOM-LCA Viterbi decoding) with deterministic safety fallbacks, **`1.000` mean F1** GFM Markdown rendering (`0.19 ms/page`), KaTeX / MathJax / MathML → LaTeX recovery, 20-language publication dates (`0.945` F1 at `0.31 ms/page`), JSON-LD / OpenGraph metadata, anti-bot, CAPTCHA, login-wall, interstitial & WAF block detection (`Barrier`), completeness warnings (`Coverage`), and worker arena recycling (`ProcessWorkspace`).
- **`yolowhtml-dom` (Foundation Crate — Zero-Copy Arena HTML5 DOM & CSS Selectors)**: Parses HTML into a contiguous `Vec<Node>` arena indexed by `u32` `NodeId`, resolves React 18+ Streaming SSR `<div hidden id="S:x">` → `<template id="B:x">` slots zero-copy in arena, implements HTML5 tree-building rules that affect content structure (implicit tags, auto-closing, foster parenting, foreign SVG/MathML, fragment & `scripting=false` modes), decodes all HTML5 named entities, and evaluates CSS selectors (`Selector::parse`, `:nth-child`, `:not`). Also re-exported as `yolowhtml::yolowhtml_dom`.
- **Runtime-Detected AVX2 SIMD (`#![deny(unsafe_op_in_unsafe_fn)]`)**: Targeted, audited `unsafe` blocks are used for runtime-guarded x86_64 AVX2 hot loops (8-block parallel oblivious trees, 32-byte `vpshufb` Markdown escape bypass, 32-byte non-whitespace & digit scanners) and masked/bounded `get_unchecked` indexing in the compact content-model oblivious-tree evaluator; scalar paths deliver bit-identical results across all platforms.
- **Bounded Input & Adversarial Safety**: Inputs larger than `yolowhtml_dom::MAX_INPUT_LEN` (1 GiB) are cut at a UTF-8 character boundary (`Html::is_truncated()` / `Coverage::input_truncated()`); block extraction and media rescue use explicit-stack iteration (0 panics across 7,005 adversarial & deep-nested HTML fixtures).
- **Part of the `yolow*` Ecosystem**: One of the 6 independent, MIT-licensed pure-Rust crates powering [PageSift](https://github.com/YOLOW92/pagesift) alongside `yolow64`, `yolowzstd`, `yolowpdf`, `yolowdoc`, and `yolowsyntax` (see [`yolow*` Ecosystem](#yolow-ecosystem) below).

## Story

When [PageSift](https://github.com/YOLOW92/pagesift) started crawling the open web for AI agents, its HTML pipeline hit two walls almost immediately.

First, general-purpose HTML parsers allocate a heap node for every tag and attribute, and typical extraction pipelines parse the same HTML three or four times—once for metadata and OpenGraph tags, once for publication dates, once for Readability main-content scoring, and once more to convert the surviving DOM into Markdown. Under 16-worker concurrency across millions of pages, allocator contention and repeated DOM builds dominated CPU time and pushed per-worker peak memory into the hundreds of megabytes—or past 1 GB.

Second, heuristic single-node pickers like Readability struggle on modern multi-region layouts (product pages, forums, documentation, recipes, and React Streaming SSR shells), while naive Markdown converters mangle GFM tables, drop `<br>` line breaks, lose KaTeX/MathJax/MathML formulas, or over-escape `a_b_c` and `2 * 3` while forgetting literal `1.` at the start of a line.

So we built a layered architecture exposed as two published crates (the workspace also contains internal test/allocator support crates):
1. **`yolowhtml` (Top-Level Extraction & Markdown Engine)**: the primary crate most users install. It calls `yolowhtml-dom` **once per standard page** (re-parsing only if a thin `<noscript>` fallback shell triggers unwrap) and runs every extraction pass on that same in-memory DOM tree—metadata and 20-language publication dates, a 16.2 KiB L1-resident two-stage pure-DOM statistical content model (`16,592 B` in memory: 160 Stage-1 trees + 36 Stage-2 trees; `15.7 KiB` net payload) trained strictly on permissively licensed data (Apache-2.0 & CC BY 4.0) with automatic deterministic fallbacks (three internal relaxation tiers: `LinkBlocks` → `All` → `Hidden`, followed by `<noscript>` unwrap → `VideoObject` JSON-LD), and CommonMark/GFM rendering with `1.000` structural fidelity.
2. **`yolowhtml-dom` (Underlying Zero-Copy Arena HTML5 Parser)**: the DOM foundation crate. Every node is a compact struct inside a single `Vec<Node>` indexed by `u32`, borrowing slices directly from the input `&str` whenever text has no character entities, resolving React 18+ Streaming SSR slots in place, implementing WHATWG HTML5 tree-building rules that affect content structure, and providing standalone CSS selector matching.

---

## Install

```toml
[dependencies]
yolowhtml = "0.2"

# Optional: if you only need the zero-copy HTML5 arena DOM and CSS selectors:
yolowhtml-dom = "0.2"
```

---

## Usage

### 1. HTML to Clean Markdown, Metadata & Publication Dates (`yolowhtml`)

```rust
use yolowhtml::{Options, process};

let html = r#"
<!doctype html>
<html lang="en">
<head>
  <title>Understanding Arena DOMs — Tech Blog</title>
  <meta property="article:published_time" content="2026-10-21T09:30:00+02:00">
</head>
<body>
  <nav><a href="/">Home</a> · <a href="/about">About</a></nav>
  <article>
    <h1>Understanding Arena DOMs</h1>
    <p>Storing nodes in a flat <code>Vec&lt;Node&gt;</code> avoids per-node heap overhead.</p>
    <p>Inline math like <span class="katex"><math><semantics><annotation encoding="application/x-tex">E = mc^2</annotation></semantics></math></span> stays intact.</p>
  </article>
  <footer>Copyright 2026</footer>
</body>
</html>
"#;

let doc = process(html, &Options::default());
assert!(doc.markdown.starts_with("# Understanding Arena DOMs"));
assert!(doc.markdown.contains("$E = mc^2$"));
assert!(!doc.markdown.contains("Copyright 2026"));
assert_eq!(
    doc.metadata.published_time.as_deref(),
    Some("2026-10-21T09:30:00+02:00")
);
```

### 2. Zero-Allocation Arena Reuse Across Workers (`ProcessWorkspace`)

In high-throughput crawlers or multi-threaded batch jobs, keep one `ProcessWorkspace` per worker thread to recycle both the DOM node arena and the extraction buffers across pages:

```rust
use yolowhtml::{Options, ProcessWorkspace, process_with_workspace};

let opts = Options::default();
let mut ws = ProcessWorkspace::default();

for page_html in ["<main><h1>Page 1</h1><p>First body.</p></main>", "<main><h1>Page 2</h1><p>Second body.</p></main>"] {
    let doc = process_with_workspace(page_html, &opts, &mut ws);
    println!("{}", doc.markdown);
}
```

### 3. Direct HTML5 Arena DOM & CSS Selectors (`yolowhtml-dom`)

```rust
use yolowhtml_dom::{Html, Selector};

let dom = Html::parse(r#"<div class="post"><p>First &amp; foremost<p>Second item</div>"#);
let sel = Selector::parse("div.post > p:nth-child(2)").unwrap();

let texts: Vec<String> = dom.select(&sel).map(|n| n.text()).collect();
assert_eq!(texts, ["Second item"]);
```

---

## Benchmarks

All numbers below were measured on the **same machine**: Intel Core i7-10700 (8C/16T, 15 GB RAM, NVMe SSD, Linux x86_64). `yolowhtml 0.2.0` was measured with `--release` (Fat LTO); competitor numbers are from the recorded PageSift HTML benchmark suite on the exact same machine.

### 1. Speed & Latency (Single Thread, Lower Is Faster ↓)

| Workload | Metric | `yolowhtml 0.2.0` | Competing Tools / Prior Baseline (Same Machine) | Speedup vs Next Best / Prior |
|---|---|---:|---|---:|
| **HTML → Markdown** (600 generated docs, full page) | mean ms/page ↓ | **0.19 ms** | `Turndown` `1.95 ms` · `Crawl4AI` `2.00 ms` · `html2text` `2.10 ms` · `markdownify` `5.40 ms` · `MarkItDown` `9.10 ms` · `Defuddle` `132 ms` | **10.3×** |
| **Main Content — AEB** (181 news pages) | p50 ms/page ↓ | **0.57 ms** *(p95 `1.23 ms`)* | `dom_smoothie` `3.65 ms` · `crw` `8.65 ms` · `go-readability` `22.94 ms` · `trafilatura` `29.93 ms` · `jina-reader` `97.01 ms` · `Readability` `99.90 ms` · `Crawl4AI` `120.02 ms` | **6.4×** *(52.5× vs trafilatura)* |
| **Main Content — WebMainBench** (545 pages) | p50 / mean ms/page ↓ | **0.70 / 1.21 ms** *(p95 `3.15 ms`)* | `v0.1.3` baseline `0.892×` time ratio | **12% faster vs v0.1.3** |
| **Publication Dates** (htmldate 1,000 pages, date search) | mean ms/page ↓ | **0.31 ms** | `htmldate` (fast) `2.00 ms` · `htmldate` (extensive) `4.04 ms` · `trafilatura` `9.79 ms` · `newspaper4k` `11.74 ms` | **6.45×** *(13.0× vs extensive)* |
| **Synthetic Large Pages (`perf_gate`)** | median ms ↓ | **1.75 ms** (blog 100 KB) / **7.08 ms** (wiki 250 KB) | `v0.1.3`: `2.36 ms` (blog) / `9.04 ms` (wiki) | **-25.8% / -21.7%** |

### 2. Extraction Quality & Structural Fidelity (Higher Is Better ↑)

<p align="center">
  <img src="docs/figures/quality-f1-bench.svg" alt="yolowhtml v0.2.0 Extraction Quality & Markdown Fidelity" width="100%">
</p>

| Benchmark Suite | Metric | `yolowhtml 0.2.0` | Competing Tools / Prior Baseline (Same Machine, PageSift Suite) |
|---|---|---:|---|
| **HTML → Markdown Fidelity** (600 docs, 15 categories) | Mean F1 ↑ | **1.000** | `markdownify` `0.936` · `Defuddle` `0.912` · `html2text` `0.852` · `MarkItDown` `0.812` · `Turndown` `0.799` · `Crawl4AI` `0.787` |
| **Main Content — AEB** (181 news pages, official pooled) | F1 ↑ | **0.953** *(P `0.920` / R `0.989`)* | `trafilatura` `0.949` · `Readability` `0.937` · `dom_smoothie` `0.936` · `jina-reader` `0.932` · `go-readability` `0.921` · `crw` `0.848` · `Crawl4AI` `0.791` |
| **Main Content — WebMainBench** (545-page blind eval) | F1 ↑ | **0.880** *(P `0.889` / R `0.919`)* | `Readability + Turndown` `0.840`\* · `trafilatura` `0.833`\* · `Essence` `0.797` · `Resiliparse` `0.796`\* · `crw` `0.761`\* · `newspaper4k` `0.706`\* |
| **Main Content — WCXB Test** (511 pages, zero WCXB training) | F1 ↑ | **0.880** *(P `0.881` / R `0.917`)* | `Readability + Turndown` `0.848`\* · `trafilatura` `0.839`\* · `crw` `0.815`\* · `Resiliparse` `0.777`\* · `newspaper4k` `0.738`\* |
| **Main Content — CleanEval** (730 pages, blind) | F1 ↑ | **0.928** *(P `0.934` / R `0.947`, `0.92 ms/p`)* | `v0.1.3`: `0.928` (`0.957×` time ratio) |
| **Main Content — GoogleTrends-2017** (179 pages, blind) | F1 ↑ | **0.868** *(P `0.896` / R `0.881`, `1.32 ms/p`)* | `v0.1.3`: `0.859` (`+0.009`) |
| **Publication Dates — htmldate** (1,000 pages, hold-out) | F1 ↑ | **0.945** | `htmldate` (extensive) `0.945` (`4.04 ms`) · `trafilatura` `0.944` · `htmldate` (fast) `0.924` · `newspaper4k` `0.802` |

*\*Note: Marked competitor scores on WebMainBench and WCXB are from the frozen 150-page A1 sample of the PageSift mixed benchmark on the same machine (`Essence` was evaluated on the full 545-page WebMainBench calibration split; all AEB competitors were evaluated on the full 181-page AEB corpus).*

### 3. Peak Process Memory

Measured on the same machine in the PageSift 1.1 single-process CLI benchmark on the A2 real-web HTML corpus: **`19.75 MB`** (`~19.8 MB`) peak RSS vs. `trafilatura` (`123 MB`, `6.2×` higher) and `Readability + Turndown` (`1,200 MB`, `60.8×` higher). For long-running workers or multi-page services, callers can additionally reuse DOM and extraction buffers across pages via `process_with_workspace()`.

<p align="center">
  <img src="docs/figures/memory-bench.svg" alt="yolowhtml Peak Process Memory Benchmark" width="100%">
</p>

---

## Architecture

<p align="center">
  <img src="docs/figures/architecture.svg" alt="yolowhtml v0.2.0 Architecture Diagram" width="100%">
</p>

---

## `yolow*` Ecosystem

All `yolow*` crates are independent, MIT-licensed pure-Rust libraries (Rust 1.89+, zero C toolchain dependencies) that power [PageSift](https://github.com/YOLOW92/pagesift) and can be used standalone:

- [`yolow64`](https://github.com/YOLOW92/yolow64) — SIMD/assembly Base64 codec (AVX-512 / AVX2 / NEON, streaming & parallel)
- [`yolowzstd`](https://github.com/YOLOW92/yolowzstd) — Hardware-accelerated Zstandard (RFC 8878) codec with multi-core parallel frames
- [`yolowhtml`](https://github.com/YOLOW92/yolowhtml) — Zero-copy Arena HTML5 parser, two-stage main-content extractor & Markdown engine *(this crate)*
- [`yolowpdf`](https://github.com/YOLOW92/yolowpdf) — SIMD PDF-to-Markdown library & pure-Rust CUDA/CPU OCR engine
- [`yolowdoc`](https://github.com/YOLOW92/yolowdoc) — Pure-Rust Office, e-book, archive, email & database document-to-Markdown parsers
- [`yolowsyntax`](https://github.com/YOLOW92/yolowsyntax) — Hardware-accelerated tree-sitter runtime & 41-language code outline extractor

---

## License

MIT License — see [LICENSE](LICENSE), [THIRD-PARTY.md](THIRD-PARTY.md), and [UPSTREAM.md](UPSTREAM.md).
