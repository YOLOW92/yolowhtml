<div align="center">

# yolowhtml

**零拷贝 Arena HTML5 解析器、两阶段统计网页正文提取与 1.000-F1 Markdown 渲染引擎**

[**English**](../README.md) · [**简体中文**](README.zh-CN.md) · [**更新日志**](../CHANGELOG.md)

[![Crates.io](https://img.shields.io/crates/v/yolowhtml.svg)](https://crates.io/crates/yolowhtml)
[![Docs.rs](https://docs.rs/yolowhtml/badge.svg)](https://docs.rs/yolowhtml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](../LICENSE)
[![Rust: 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](../Cargo.toml)

</div>

纯 Rust 实现的 HTML5 解析器（`yolowhtml-dom`）与网页正文提取 / Markdown 渲染 / 元数据 / 发布日期识别引擎（`yolowhtml`），自 [PageSift](https://github.com/YOLOW92/pagesift) 独立拆分并以 **MIT 许可证**开源。常规页面**只构建一棵连续内存的 `Vec<Node>` Arena DOM 树**（仅当页面几乎为空且命中 `<noscript>` 兜底时才会触发一次兜底重解析），就地归位 React 18+ Streaming SSR 乱序槽位，通过仅 **16.2 KiB** 驻留 L1 缓存的两阶段统计 DOM 内容模型与运行时自适应 AVX2 SIMD 加速（全平台提供逐 bit 等价标量路径），一次性完成元数据、发布日期、正文抽取、拦截页检测与高保真 Markdown 渲染。

<p align="center">
  <img src="figures/hero-html-bench.svg" alt="yolowhtml v0.2.0 HTML 转 Markdown 与正文提取基准评测" width="100%">
</p>

---

## 核心特性速览

- **`yolowhtml`（主包 — HTML 转 Markdown 与正文提取引擎）**：基于 `yolowhtml-dom` 构建的一站式入口（`process(html, &opts)`）。内置 **122 维纯 DOM 跨学科两阶段对称决策树内容模型**（1-WL 子树同构哈希、Euler-Tour $O(1)$ DOM-LCA、双向 RTS 平滑、Empirical Bayes 容器收缩、精确贝叶斯 F1 最优阈值与 DOM-LCA Viterbi 解码）与确定性兜底链，GFM Markdown 渲染 600 篇文档 15 类结构平均 F1 达 **`1.000`**（仅 **`0.19 ms/页`**），支持 KaTeX / MathJax / MathML → LaTeX 公式还原、20 种语言单趟发布日期识别（htmldate 1,000 页留出集 F1 **`0.945`**，仅 **`0.31 ms/页`**）、JSON-LD / OpenGraph 元数据、反爬挑战、验证码、登录墙、中间页与 WAF 封禁识别（`Barrier`）、完整度诊断警告（`Coverage`）及工作线程 Arena 复用（`ProcessWorkspace`）。
- **`yolowhtml-dom`（底座包 — 零拷贝 Arena HTML5 DOM 与 CSS 选择器）**：将 HTML 解析为连续内存的 `Vec<Node>` Arena 树（以 `u32` `NodeId` 索引），在 Arena 内零拷贝归位 React 18+ Streaming SSR `<div hidden id="S:x">` → `<template id="B:x">` 槽位，实现影响正文结构的 HTML5 建树规则（隐式标签、自动闭合、表格 foster parenting、SVG/MathML 外部命名空间、片段解析与 `scripting=false` 模式）、完整 HTML5 命名字符实体解码，以及 CSS 选择器引擎（`Selector::parse`、`:nth-child`、`:not`）。同时也通过 `yolowhtml::yolowhtml_dom` 直接重导出。
- **受控运行时 AVX2 SIMD 加速（`#![deny(unsafe_op_in_unsafe_fn)]`）**：经过审计的 `unsafe` 仅用于运行时 `is_x86_feature_detected!("avx2")` 守卫的 x86_64 AVX2 热循环（8 块并行对称树、32 字节 `vpshufb` Markdown 零转义快路径、32 字节非空白与数字扫描）以及紧凑内容模型对称决策树中经位掩码定界的 `get_unchecked` 索引，标量路径在所有架构上均提供逐 bit 等价结果。
- **有界输入与对抗鲁棒性**：超过 `yolowhtml_dom::MAX_INPUT_LEN`（1 GiB）的输入在 UTF-8 字符边界安全截断（`Html::is_truncated()` / `Coverage::input_truncated()`）；正文块切分与媒体保全全量采用显式栈迭代，通过 7,005 份对抗/超深嵌套 HTML 压测零 panic。
- **`yolow*` 开源组件家族**：驱动 [PageSift](https://github.com/YOLOW92/pagesift) 的 6 个独立 MIT 纯 Rust 库之一，与 `yolow64`、`yolowzstd`、`yolowpdf`、`yolowdoc`、`yolowsyntax` 组成完整生态（详见文末 [`yolow*` 生态组件](#yolow-生态组件)）。

## 背后的故事（Story）

在开发 [PageSift](https://github.com/YOLOW92/pagesift) 的过程中，网页 HTML 处理管线几乎立刻撞上了两堵墙。

第一堵墙是**内存与重复建树**。通用 HTML 解析器往往为每个节点、属性单独分配堆内存，而常见的抓取管线为了提取元数据、识别发布时间、运行 Readability 正文打分、再把结果转成 Markdown，往往把同一份 HTML 反复解析三四遍。在 16 路并发抓取数百万真实网页时，分配器锁竞争与重复建树吞噬了大量 CPU，单 worker 峰值内存动辄达到数百 MB 乃至超过 1 GB。

第二堵墙是**正文误裁与 Markdown 结构失真**。传统的 Readability 单节点挑选算法遇到产品页、论坛、文档站、食谱页或 React Streaming SSR 乱序外壳时容易丢掉正文；而常见的 HTML-to-Markdown 库要么丢掉表格和 `<br>` 换行，要么把 KaTeX / MathJax / MathML 数学公式变成乱码，要么把正文里的 `a_b_c`、`2 * 3` 满篇乱加反斜杠，却忘了转义行首的 `1.`。

于是我们从零设计了清晰分层的两个对外发布 crate（工作区另含内部测试与分配器支撑 crate）：
1. **`yolowhtml`（上层主包 — 正文提取与 Markdown 渲染引擎）**：绝大多数用户直接安装的入口 crate。它对常规页面只调用一次底层 `yolowhtml-dom`（仅薄页命中 `<noscript>` 兜底展开时才触发一次兜底重解析），然后**直接复用同一棵内存 DOM 树**完成全部提取步骤——包括 JSON-LD/meta 与 20 语种发布日期扫描、仅 16.2 KiB L1 缓存驻留的两阶段统计 DOM 正文模型（内存驻留 `16,592 B`：Stage-1 160 棵树 + Stage-2 36 棵树，净数据 `15.7 KiB`，严格基于 Apache-2.0 / CC BY 4.0 纯宽松数据训练）叠加多级确定性放宽兜底（内部三档放宽策略 `LinkBlocks` → `All` → `Hidden`，随后尝试 `<noscript>` 展开与 `VideoObject` JSON-LD），以及 `1.000` F1 保真度的 CommonMark/GFM 渲染。
2. **`yolowhtml-dom`（底层底座包 — 零拷贝 Arena HTML5 解析器与选择器）**：负责将原始 HTML 字符串解析为紧凑的 DOM 树。所有节点存放在单个连续的 `Vec<Node>` 中并用 `u32` 下标互相引用；不含字符实体的文本与属性直接切片借用源字符串 `&str`；内置 React 18+ Streaming SSR 槽位零拷贝归位、影响正文结构的 WHATWG HTML5 建树规则与独立 CSS 选择器引擎。

---

## 安装

```toml
[dependencies]
yolowhtml = "0.2"

# 如果只需要零拷贝 HTML5 Arena DOM 和 CSS 选择器：
yolowhtml-dom = "0.2"
```

---

## 快速上手

### 1. HTML 转干净 Markdown、元数据与发布日期（`yolowhtml`）

```rust
use yolowhtml::{Options, process};

let html = r#"
<!doctype html>
<html lang="zh-CN">
<head>
  <title>深入理解 Arena DOM — 技术博客</title>
  <meta property="article:published_time" content="2026-10-21T09:30:00+08:00">
</head>
<body>
  <nav><a href="/">首页</a> · <a href="/about">关于</a></nav>
  <article>
    <h1>深入理解 Arena DOM</h1>
    <p>将节点紧凑存放在 <code>Vec&lt;Node&gt;</code> 中可以彻底消除逐节点堆分配开销。</p>
    <p>行内公式如 <span class="katex"><math><semantics><annotation encoding="application/x-tex">E = mc^2</annotation></semantics></math></span> 会自动还原为 LaTeX。</p>
  </article>
  <footer>Copyright 2026</footer>
</body>
</html>
"#;

let doc = process(html, &Options::default());
assert!(doc.markdown.starts_with("# 深入理解 Arena DOM"));
assert!(doc.markdown.contains("$E = mc^2$"));
assert!(!doc.markdown.contains("Copyright 2026"));
assert_eq!(
    doc.metadata.published_time.as_deref(),
    Some("2026-10-21T09:30:00+08:00")
);
```

### 2. 工作线程级零分配 Arena 复用（`ProcessWorkspace`）

在高吞吐抓取器或批处理任务中，每个工作线程持有一个 `ProcessWorkspace`，即可跨页面复用 DOM 节点池与抽取缓冲区：

```rust
use yolowhtml::{Options, ProcessWorkspace, process_with_workspace};

let opts = Options::default();
let mut ws = ProcessWorkspace::default();

for page_html in ["<main><h1>第一页</h1><p>正文一。</p></main>", "<main><h1>第二页</h1><p>正文二。</p></main>"] {
    let doc = process_with_workspace(page_html, &opts, &mut ws);
    println!("{}", doc.markdown);
}
```

### 3. 单独使用 HTML5 Arena DOM 与 CSS 选择器（`yolowhtml-dom`）

```rust
use yolowhtml_dom::{Html, Selector};

let dom = Html::parse(r#"<div class="post"><p>第一段 &amp; 导语<p>第二段正文</div>"#);
let sel = Selector::parse("div.post > p:nth-child(2)").unwrap();

let texts: Vec<String> = dom.select(&sel).map(|n| n.text()).collect();
assert_eq!(texts, ["第二段正文"]);
```

---

## 基准评测

以下全部数据均在**同一台机器**上实测：Intel Core i7-10700（8 核 16 线程，15 GB 内存，NVMe SSD，Linux x86_64）。`yolowhtml 0.2.0` 使用 `--release`（Fat LTO）实测；竞品成绩取自同机 PageSift HTML 基准套件历史实测记录。

### 1. 速度与延迟对比（单线程，越低越快 ↓）

| 工作负载 | 指标 | `yolowhtml 0.2.0` | 同机竞品 / 前代基线 | 相对最快竞品 / 前代领先 |
|---|---|---:|---|---:|
| **HTML → Markdown**（600 篇生成文档，整页转换） | 均值 ms/页 ↓ | **0.19 ms** | `Turndown` `1.95 ms` · `Crawl4AI` `2.00 ms` · `html2text` `2.10 ms` · `markdownify` `5.40 ms` · `MarkItDown` `9.10 ms` · `Defuddle` `132 ms` | **10.3×** |
| **网页正文 — AEB 新闻集**（181 页） | p50 ms/页 ↓ | **0.57 ms** *(p95 `1.23 ms`)* | `dom_smoothie` `3.65 ms` · `crw` `8.65 ms` · `go-readability` `22.94 ms` · `trafilatura` `29.93 ms` · `jina-reader` `97.01 ms` · `Readability` `99.90 ms` · `Crawl4AI` `120.02 ms` | **6.4×** *(快 trafilatura 52.5×)* |
| **网页正文 — WebMainBench**（545 页） | p50 / 均值 ms/页 ↓ | **0.70 / 1.21 ms** *(p95 `3.15 ms`)* | 较 `v0.1.3` 耗时几何平均比 `0.892×` | **较 v0.1.3 快 12%** |
| **发布日期提取**（htmldate 1,000 页，日期搜索） | 均值 ms/页 ↓ | **0.31 ms** | `htmldate` (fast) `2.00 ms` · `htmldate` (extensive) `4.04 ms` · `trafilatura` `9.79 ms` · `newspaper4k` `11.74 ms` | **6.45×** *(快 extensive 13.0×)* |
| **合成大页门禁（`perf_gate`）** | 中位 ms ↓ | **1.75 ms**（100 KB 博客）/ **7.08 ms**（250 KB 维基） | `v0.1.3`：`2.36 ms`（博客）/ `9.04 ms`（维基） | **-25.8% / -21.7%** |

### 2. 正文提取质量与 Markdown 结构保真度（越高越好 ↑）

<p align="center">
  <img src="figures/quality-f1-bench.svg" alt="yolowhtml v0.2.0 提取质量与 Markdown 保真度评测" width="100%">
</p>

| 评测集 | 指标 | `yolowhtml 0.2.0` | 同机竞品 / 前代基线（PageSift 基准套件） |
|---|---|---:|---|
| **HTML → Markdown 保真度**（600 篇文档，15 类结构） | 平均 F1 ↑ | **1.000** | `markdownify` `0.936` · `Defuddle` `0.912` · `html2text` `0.852` · `MarkItDown` `0.812` · `Turndown` `0.799` · `Crawl4AI` `0.787` |
| **网页正文 — AEB 新闻集**（181 页，官方 pooled） | F1 ↑ | **0.953** *(P `0.920` / R `0.989`)* | `trafilatura` `0.949` · `Readability` `0.937` · `dom_smoothie` `0.936` · `jina-reader` `0.932` · `go-readability` `0.921` · `crw` `0.848` · `Crawl4AI` `0.791` |
| **网页正文 — WebMainBench**（545 页盲测） | F1 ↑ | **0.880** *(P `0.889` / R `0.919`)* | `Readability + Turndown` `0.840`\* · `trafilatura` `0.833`\* · `Essence` `0.797` · `Resiliparse` `0.796`\* · `crw` `0.761`\* · `newspaper4k` `0.706`\* |
| **网页正文 — WCXB 测试集**（511 页，零 WCXB 训练） | F1 ↑ | **0.880** *(P `0.881` / R `0.917`)* | `Readability + Turndown` `0.848`\* · `trafilatura` `0.839`\* · `crw` `0.815`\* · `Resiliparse` `0.777`\* · `newspaper4k` `0.738`\* |
| **网页正文 — CleanEval**（730 页盲测） | F1 ↑ | **0.928** *(P `0.934` / R `0.947`，`0.92 ms/页`)* | `v0.1.3`：`0.928`（耗时比 `0.957×`） |
| **网页正文 — GoogleTrends-2017**（179 页盲测） | F1 ↑ | **0.868** *(P `0.896` / R `0.881`，`1.32 ms/页`)* | `v0.1.3`：`0.859`（`+0.009`） |
| **发布日期 — htmldate**（1,000 页留出集） | F1 ↑ | **0.945** | `htmldate` (extensive) `0.945`（`4.04 ms`）· `trafilatura` `0.944` · `htmldate` (fast) `0.924` · `newspaper4k` `0.802` |

*\*注：带 `*` 标注的 WebMainBench 与 WCXB 竞品分数取自同机 PageSift 混合基准 A1 150 页冷冻采样口径（`Essence` 为同机 545 页全量口径；AEB 全部竞品均为 181 页全量同机实测）。*

### 3. 单进程峰值内存

以下内存对比测自同机 PageSift 1.1 单进程 CLI 基准（A2 真实网页 HTML 语料）：峰值 RSS 为 **`19.75 MB`**（约 `19.8 MB`），对比 `trafilatura`（`123 MB`，高出 `6.2×`）与 `Readability + Turndown`（`1,200 MB`，高出 `60.8×`）。在常驻工作进程或高并发批处理服务中，还可配合 `process_with_workspace()` 跨页复用 DOM 与抽取缓冲。

<p align="center">
  <img src="figures/memory-bench.svg" alt="yolowhtml 峰值内存对比" width="100%">
</p>

---

## 架构概览

<p align="center">
  <img src="figures/architecture.svg" alt="yolowhtml v0.2.0 架构图" width="100%">
</p>

---

## `yolow*` 生态组件

全部 `yolow*` crate 均为独立维护、**MIT 许可**的纯 Rust 库（Rust 1.89+，无需原生 C 工具链），既是 [PageSift](https://github.com/YOLOW92/pagesift) 的核心依赖，也可单独集成使用：

- [`yolow64`](https://github.com/YOLOW92/yolow64) — 硬件加速 Base64 编解码库（AVX-512 / AVX2 / NEON，支持流式与多核并行）
- [`yolowzstd`](https://github.com/YOLOW92/yolowzstd) — 硬件加速 Zstandard（RFC 8878）编解码库，内置零依赖多核并行帧引擎
- [`yolowhtml`](https://github.com/YOLOW92/yolowhtml) — 零拷贝 Arena HTML5 解析器、两阶段网页正文提取与 Markdown 渲染引擎 *（当前库）*
- [`yolowpdf`](https://github.com/YOLOW92/yolowpdf) — SIMD PDF 转 Markdown 解析库与纯 Rust CUDA/CPU OCR 引擎
- [`yolowdoc`](https://github.com/YOLOW92/yolowdoc) — 纯 Rust 办公文档、电子书、压缩包、邮件与数据库转 Markdown 解析库
- [`yolowsyntax`](https://github.com/YOLOW92/yolowsyntax) — 硬件加速 tree-sitter 解析运行时与 41 种语言代码大纲提取器

---

## 许可证

MIT 许可证 — 详见 [LICENSE](../LICENSE)、[THIRD-PARTY.md](../THIRD-PARTY.md) 和 [UPSTREAM.md](../UPSTREAM.md)。
