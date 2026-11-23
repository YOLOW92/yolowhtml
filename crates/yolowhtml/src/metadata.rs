use url::Url;
use yolowhtml_dom::{Html, Tag};

use crate::dates::{self, normalize};
use crate::dom::{NodeR, collapse_whitespace, element};
use crate::extract::Skipper;
use crate::jsonld;

/// 页面元数据。字段对应 Firecrawl `metadata` 里的同名字段。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Metadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub language: Option<String>,
    pub keywords: Option<String>,
    pub robots: Option<String>,
    /// 依次取 JSON-LD、meta。
    pub author: Option<String>,
    pub canonical_url: Option<String>,
    pub favicon: Option<String>,
    /// 原始发布日期（见 [`crate::dates`]）：RFC 3339，保留页面上写的时区偏移（`2024-06-24T08:00:00+08:00`）；
    /// 只知道日期时只有日期（`2024-06-24`）。
    pub published_time: Option<String>,
    /// 最后修改时间：依次取 JSON-LD、meta、`<time itemprop=dateModified>`，格式同 `published_time`。
    pub modified_time: Option<String>,
    /// 页面自己声明是一篇文章：JSON-LD 里有文章类节点，或者 `og:type` 是 `article`。
    pub is_article: bool,
    /// `og:*`、`twitter:*`、`article:*` 和 `dc.*` 这类 meta，按出现顺序保留原始键名。
    pub extra: Vec<(String, String)>,
    /// 页面里解析成功的 JSON-LD 块，按出现顺序原样保留，供下游直接消费。
    pub json_ld: Vec<serde_json::Value>,
    /// 正文为空、用 JSON-LD `VideoObject` 兜底生成了 Markdown。
    pub video_fallback: bool,
    /// `<link rel="alternate" hreflang="…">` 声明的其他语言版本：(语言, 绝对地址)，按出现顺序。
    /// 语言切换常常是脚本画的菜单，页面里只有这里写着英文版在哪。
    pub alternates: Vec<(String, String)>,
}

fn clean(s: &str) -> Option<String> {
    let s = collapse_whitespace(s);
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn resolve(base: Option<&Url>, href: &str) -> String {
    match base {
        Some(b) => b
            .join(href)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| href.to_string()),
        None => href.to_string(),
    }
}

pub(crate) fn extract(html: &Html<'_>, source: &str, base: Option<&Url>) -> Metadata {
    extract_with_skipper(html, source, base, None).0
}

/// 提取页面元数据并返回第一个 `<title>` 的原始文本（供后续文章模式复用，免重复扫 DOM）。
pub(crate) fn extract_with_skipper(
    html: &Html<'_>,
    source: &str,
    base: Option<&Url>,
    skipper: Option<&Skipper>,
) -> (Metadata, Option<String>) {
    let mut m = Metadata::default();
    let mut title_tag = None;
    let mut raw_title = None;
    let mut og_title = None;
    let mut og_description = None;
    let mut ld_blocks = Vec::new();
    // 按出现顺序收集的候选值，取第一个能解析的
    let mut meta_published = Vec::new();
    let mut meta_modified = Vec::new();
    let mut time_modified = Vec::new();
    let mut citation_authors: Vec<String> = Vec::new();
    let mut citation_title = None;
    let mut date_head = dates::Head::default();

    // 一遍遍历同时完成 metadata 与 dates::Head 收集；in_content_skip 追踪 dates::collect_head
    // 原先跳过的 <p>/<table>/<ul>/<ol> 子树，保证 dates::Head 逐节点一致。
    #[allow(clippy::too_many_arguments)]
    fn walk<'a>(
        parent: NodeR<'a>,
        in_content_skip: bool,
        base: Option<&Url>,
        m: &mut Metadata,
        title_tag: &mut Option<String>,
        raw_title: &mut Option<String>,
        og_title: &mut Option<String>,
        og_description: &mut Option<String>,
        ld_blocks: &mut Vec<String>,
        meta_published: &mut Vec<String>,
        meta_modified: &mut Vec<String>,
        time_modified: &mut Vec<String>,
        citation_authors: &mut Vec<String>,
        citation_title: &mut Option<String>,
        date_head: &mut dates::Head<'a>,
    ) {
        for node in parent.children() {
            let Some(el) = element(&node) else {
                continue;
            };
            let tag = el.tag();
            match tag {
                Tag::Svg | Tag::Style | Tag::Code | Tag::Pre => continue,
                Tag::Html => {
                    if m.language.is_none() {
                        m.language = el.attr("lang").and_then(clean);
                    }
                }
                Tag::Title if title_tag.is_none() => {
                    let text: String = node.descendants().filter_map(|d| d.as_text()).collect();
                    title_tag.clone_from(&clean(&text));
                    if raw_title.is_none() {
                        *raw_title = Some(text);
                    }
                    continue;
                }
                Tag::Meta => {
                    if !in_content_skip {
                        if date_head.og_image.is_none() && el.attr("property") == Some("og:image") {
                            date_head.og_image = el.attr("content").map(str::to_string);
                        }
                        date_head.metas.push(node);
                    }
                    let key = el
                        .attr("name")
                        .or_else(|| el.attr("property"))
                        .or_else(|| el.attr("itemprop"));
                    let (Some(key), Some(content)) = (key, el.attr("content").and_then(clean))
                    else {
                        continue;
                    };
                    let lower = key.trim().to_ascii_lowercase();
                    match lower.as_str() {
                        "description" => set_once(&mut m.description, content.clone()),
                        "keywords" => set_once(&mut m.keywords, content.clone()),
                        "robots" => set_once(&mut m.robots, content.clone()),
                        "author" | "dc.creator" | "dcterms.creator" | "parsely-author"
                        | "sailthru.author" | "article:author"
                            if !content.starts_with("http") =>
                        {
                            set_once(&mut m.author, content.clone())
                        }
                        "citation_author" => citation_authors.push(content.clone()),
                        "citation_title" => set_once(citation_title, content.clone()),
                        "citation_journal_title"
                        | "citation_conference_title"
                        | "citation_doi"
                        | "citation_pdf_url"
                        | "citation_arxiv_id" => {
                            m.extra.push((key.trim().to_string(), content.clone()))
                        }
                        "og:title" => set_once(og_title, content.clone()),
                        "og:description" => set_once(og_description, content.clone()),
                        "article:published_time"
                        | "datepublished"
                        | "og:published_time"
                        | "publishdate"
                        | "pubdate"
                        | "date"
                        | "dc.date"
                        | "dc.date.issued"
                        | "dcterms.created"
                        | "dcterms.issued"
                        | "parsely-pub-date"
                        | "sailthru.date" => meta_published.push(content.clone()),
                        "article:modified_time"
                        | "datemodified"
                        | "og:updated_time"
                        | "dcterms.modified"
                        | "last-modified" => meta_modified.push(content.clone()),
                        _ => {}
                    }
                    if lower.starts_with("og:")
                        || lower.starts_with("twitter:")
                        || lower.starts_with("article:")
                        || lower.starts_with("dc.")
                        || lower.starts_with("dcterms.")
                    {
                        m.extra.push((key.trim().to_string(), content));
                    }
                    continue;
                }
                Tag::Script => {
                    if !in_content_skip {
                        date_head.scripts.push(node);
                    }
                    if el
                        .attr("type")
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"))
                    {
                        let text: String = node.children().filter_map(|c| c.as_text()).collect();
                        ld_blocks.push(text);
                    }
                    continue;
                }
                Tag::Time if el.attr("itemprop") == Some("dateModified") => {
                    if let Some(dt) = el.attr("datetime") {
                        time_modified.push(dt.to_string());
                    }
                    continue;
                }
                Tag::Link => {
                    if !in_content_skip
                        && date_head.canonical.is_none()
                        && el.attr("rel").is_some_and(|r| {
                            r.split_whitespace()
                                .any(|x| x.eq_ignore_ascii_case("canonical"))
                        })
                    {
                        date_head.canonical = el.attr("href").map(str::to_string);
                    }
                    if let Some(href) = el.attr("href").map(str::trim).filter(|h| !h.is_empty()) {
                        let rel = el.attr("rel").unwrap_or("");
                        let mut is_canonical = false;
                        let mut is_icon = false;
                        let mut is_alternate = false;
                        for r in rel.split_whitespace() {
                            if r.eq_ignore_ascii_case("canonical") {
                                is_canonical = true;
                            } else if r.eq_ignore_ascii_case("icon") {
                                is_icon = true;
                            } else if r.eq_ignore_ascii_case("alternate") {
                                is_alternate = true;
                            }
                        }
                        if is_canonical {
                            set_once(&mut m.canonical_url, resolve(base, href));
                        }
                        if is_icon {
                            set_once(&mut m.favicon, resolve(base, href));
                        }
                        if is_alternate
                            && let Some(lang) = el.attr("hreflang").map(str::trim)
                            && !lang.is_empty()
                            && m.alternates.len() < MAX_ALTERNATES
                        {
                            m.alternates
                                .push((lang.to_ascii_lowercase(), resolve(base, href)));
                        }
                    }
                    continue;
                }
                _ => {}
            }
            if node.first_child().is_some() {
                let next_skip =
                    in_content_skip || matches!(tag, Tag::P | Tag::Table | Tag::Ul | Tag::Ol);
                walk(
                    node,
                    next_skip,
                    base,
                    m,
                    title_tag,
                    raw_title,
                    og_title,
                    og_description,
                    ld_blocks,
                    meta_published,
                    meta_modified,
                    time_modified,
                    citation_authors,
                    citation_title,
                    date_head,
                );
            }
        }
    }

    walk(
        html.root(),
        false,
        base,
        &mut m,
        &mut title_tag,
        &mut raw_title,
        &mut og_title,
        &mut og_description,
        &mut ld_blocks,
        &mut meta_published,
        &mut meta_modified,
        &mut time_modified,
        &mut citation_authors,
        &mut citation_title,
        &mut date_head,
    );

    // 论文站（arXiv、PubMed、Google Scholar）用 citation_* 声明作者，正文里往往只有链接列表。
    // 先收进 metadata；JSON-LD 有作者时仍然以 JSON-LD 为准（下面会覆盖）。
    if m.author.is_none() && !citation_authors.is_empty() {
        m.author = Some(citation_authors.join(", "));
    }
    // 每块只解析一次：作者/日期提取和原样透传共用。透传只收解析成功的块，总量控制在一页 256 KB 以内。
    let parsed: Vec<(usize, serde_json::Value)> = ld_blocks
        .iter()
        .filter_map(|block| Some((block.len(), jsonld::parse(block)?)))
        .collect();
    let ld = jsonld::extract(parsed.iter().map(|(_, v)| v));
    let mut budget = 256 * 1024;
    m.json_ld = parsed
        .into_iter()
        .filter_map(|(len, value)| {
            if len > budget {
                return None;
            }
            budget -= len;
            Some(value)
        })
        .collect();
    // og:type=article 很多建站工具每一页都写（WordPress 的 Yoast 就是），单独不算；
    // 要么 JSON-LD 声明了文章类型，要么 og:type=article 而且有发布时间
    let og_article = m
        .extra
        .iter()
        .any(|(k, v)| k == "og:type" && v.eq_ignore_ascii_case("article"));
    let has_published = ld.published.is_some() || !meta_published.is_empty();
    if ld.author.is_some() {
        m.author = ld.author;
    }
    let first_date = |c: &[String]| c.iter().find_map(|s| normalize(s));
    m.published_time = dates::published_with_head(html, source, base.map(Url::as_str), date_head)
        .map(|d| d.render());
    m.modified_time = ld
        .modified
        .or_else(|| first_date(&meta_modified))
        .or_else(|| first_date(&time_modified));

    // Older sites omit publication metadata. Corroborate their article claim
    // with one substantial semantic article or an explicit article-body block.
    let structural_article = og_article && !ld.article && !has_published && {
        let candidates: Vec<_> = html
            .root()
            .descendants()
            .filter(|n| {
                n.as_element().is_some_and(|e| {
                    e.tag() == Tag::Article
                        || e.attr("itemprop") == Some("articleBody")
                        || skipper.map_or_else(|| crate::features::compute(e), |s| s.features(n))
                            & crate::features::TIER[0]
                            != 0
                })
            })
            .filter(|n| {
                let mut count = 0;
                let mut chars = 0;
                for p in n.descendants().filter(|d| d.tag() == Some(Tag::P)) {
                    count += 1;
                    for d in p.descendants() {
                        if let Some(t) = d.as_text() {
                            chars += t.chars().count();
                        }
                    }
                    if count >= 3 && chars >= 400 {
                        return true;
                    }
                }
                false
            })
            .collect();
        let ids: std::collections::HashSet<_> = candidates.iter().map(|n| n.id()).collect();
        candidates
            .iter()
            .filter(|n| !n.ancestors().any(|a| ids.contains(&a.id())))
            .count()
            == 1
    };
    m.is_article = ld.article || (og_article && (has_published || structural_article));
    m.title = title_tag.or(og_title).or(citation_title);
    if m.description.is_none() {
        m.description = og_description;
    }
    if m.favicon.is_none()
        && let Some(base) = base
        && let Ok(u) = base.join("/favicon.ico")
    {
        m.favicon = Some(u.to_string());
    }
    (m, raw_title)
}

impl Metadata {
    /// 解析后的 JSON-LD 块。已经在上面的提取里解析过，这里只做克隆。
    pub fn json_ld(&self) -> &[serde_json::Value] {
        &self.json_ld
    }
}

/// 最多记这么多个语言版本（多语言站点的头部可能列几十个）。
const MAX_ALTERNATES: usize = 64;

fn set_once(slot: &mut Option<String>, value: String) {
    if slot.is_none() {
        *slot = Some(value);
    }
}
