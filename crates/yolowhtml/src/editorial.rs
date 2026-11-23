//! Conservative, local evidence for otherwise unmarked editorial regions.
use crate::{dom::NodeR, extract::Skipper};
use yolowhtml_dom::{Html, Tag};

fn tokens(node: &NodeR<'_>, wanted: &[&str]) -> bool {
    node.as_element().is_some_and(|e| {
        [e.attr("class"), e.attr("id"), e.attr("itemtype")]
            .into_iter()
            .flatten()
            .any(|s| {
                s.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|t| wanted.iter().any(|w| t.eq_ignore_ascii_case(w)))
            })
    })
}

/// Exceptions are scoped to a compact attachment inside an article. Negative
/// ancestors still win, and the renderer still applies hard visibility rules.
pub(crate) fn attachment(node: &NodeR<'_>) -> bool {
    // 每个元素都要查，绝大多数不在 <article> 里：用栈数组收集近 10 层祖先，零堆分配
    let mut chain = [*node; 10];
    let mut len = 1usize;
    let mut has_article = node.tag() == Some(Tag::Article);
    for a in node.ancestors().take(9) {
        if a.tag() == Some(Tag::Article) {
            has_article = true;
        }
        chain[len] = a;
        len += 1;
    }
    if !has_article {
        return false;
    }
    let chain = &chain[..len];
    if chain.iter().any(|n| {
        tokens(
            n,
            &[
                "related",
                "recommended",
                "sponsored",
                "advertisement",
                "playlist",
                "control",
                "toolbar",
            ],
        )
    }) {
        return false;
    }
    if quotation(node) || procedural_product(node) {
        return true;
    }
    chain
        .iter()
        .take_while(|n| n.tag() != Some(Tag::Article))
        .any(|root| {
            let product = tokens(root, &["product"]) && tokens(root, &["callout"]);
            let video = root.tag() == Some(Tag::Figure) || tokens(root, &["video"]);
            if !product && !video {
                return false;
            }
            let mut count = 0usize;
            let mut chars = 0usize;
            let mut has_desc_or_price = false;
            let mut has_href = false;
            let mut has_media = false;
            let mut has_caption = false;
            for n in root.descendants() {
                count += 1;
                if count > 128 {
                    return false;
                }
                if let Some(t) = n.as_text() {
                    chars += t.chars().count();
                } else if let Some(e) = n.as_element() {
                    if product {
                        if !has_desc_or_price && tokens(&n, &["description", "price"]) {
                            has_desc_or_price = true;
                        }
                        if !has_href && e.tag() == Tag::A && e.attr("href").is_some() {
                            has_href = true;
                        }
                    } else {
                        if !has_media
                            && (e.tag() == Tag::Video
                                || e.attr("data-video-id").is_some()
                                || e.attr("data-vid").is_some())
                        {
                            has_media = true;
                        }
                        if !has_caption
                            && (e.tag() == Tag::Figcaption
                                || tokens(&n, &["caption", "description"]))
                        {
                            has_caption = true;
                        }
                    }
                }
            }
            if !(20..=2400).contains(&chars) {
                return false;
            }
            if product {
                has_desc_or_price && has_href
            } else {
                has_media && has_caption
            }
        })
}

/// A title-matched short heading plus substantial *direct* prose can identify a
/// legacy layout without article metadata. Multiple independent candidates abstain.
pub(crate) fn unmarked_root<'a>(dom: &'a Html<'a>, skipper: &Skipper) -> Option<NodeR<'a>> {
    let title = dom
        .root()
        .descendants()
        .find(|n| n.tag() == Some(Tag::Title))?
        .text();
    let signature = crate::title_match::TitleSignature::new(&title);
    let mut found = None;
    for heading in dom
        .body()
        .descendants()
        .filter(|n| matches!(n.tag(), Some(Tag::P | Tag::H1 | Tag::H2 | Tag::Div)))
    {
        let (chars, linked, _) = skipper.stats(&heading);
        if !(12..=180).contains(&chars)
            || linked != 0
            || !crate::title_match::title_agrees_with(&signature, &heading.text())
            || heading.ancestors().any(|a| skipper.skip(&a))
        {
            continue;
        }
        for parent in heading.ancestors().take(3) {
            if !matches!(parent.tag(), Some(Tag::Div | Tag::Section | Tag::Main)) {
                break;
            }
            let (size, links, count) = skipper.stats(&parent);
            if !(250..=3500).contains(&size) || links * 5 > size || count > 16 {
                continue;
            }
            let direct: String = parent.children().filter_map(|n| n.as_text()).collect();
            let sentences = direct
                .chars()
                .filter(|c| matches!(c, '.' | '。' | '!' | '！' | '?' | '？'))
                .count();
            if crate::dom::count_non_whitespace(&direct) < 200 || sentences < 3 {
                continue;
            }
            if found.is_some_and(|old| old != parent) {
                return None;
            }
            found = Some(parent);
            break;
        }
    }
    found
}

/// Compact embedded quotations retain their own text even when the publisher
/// labels the wrapper as an embed. Never protect a larger recommendation tree.
pub(crate) fn quotation(node: &NodeR<'_>) -> bool {
    let shaped = node.tag() == Some(Tag::Blockquote)
        || tokens(node, &["blockquote"])
            && node
                .ancestors()
                .take(3)
                .any(|n| n.tag() == Some(Tag::Blockquote))
        || matches!(node.tag(), Some(Tag::Div | Tag::Section))
            && node.children().any(|n| n.tag() == Some(Tag::Blockquote))
            && node.children().all(|n| {
                n.is_comment()
                    || n.as_text().is_some_and(|t| t.trim().is_empty())
                    || matches!(n.tag(), Some(Tag::Blockquote | Tag::Script))
            });
    if !shaped {
        return false;
    }
    let mut count = 0usize;
    let mut text = 0usize;
    let mut linked = 0usize;
    for n in node.descendants() {
        count += 1;
        if count > 128 {
            return false;
        }
        if let Some(t) = n.as_text() {
            text += crate::dom::count_non_whitespace(t);
        } else if n.tag() == Some(Tag::A) {
            for d in n.descendants() {
                if let Some(t) = d.as_text() {
                    linked += crate::dom::count_non_whitespace(t);
                }
            }
        }
    }
    text.saturating_sub(linked) >= 120 && linked * 2 <= text
}

/// Explicit recommendation attribution in link query metadata is stronger than
/// an incidental word in prose. Require several links and a majority of them.
pub(crate) fn recommendation_list(node: &NodeR<'_>) -> bool {
    if !matches!(node.tag(), Some(Tag::Ul | Tag::Ol)) {
        return false;
    }
    let mut links = 0;
    let mut related = 0;
    for n in node.descendants().take(256) {
        if n.tag() != Some(Tag::A) {
            continue;
        }
        let Some(href) = n.as_element().and_then(|e| e.attr("href")) else {
            continue;
        };
        links += 1;
        if href.split_once('?').is_some_and(|(_, query)| {
            let q = query.to_ascii_lowercase();
            q.contains("related") || q.contains("recommend")
        }) {
            related += 1;
        }
    }
    links >= 3 && related * 2 >= links
}

/// A standalone purchase link can be a named item in an editorial procedure.
/// Require an immediately preceding explanatory paragraph and a nearby heading.
pub(crate) fn procedural_product(node: &NodeR<'_>) -> bool {
    if node.tag() != Some(Tag::P) || !node.ancestors().any(|n| n.tag() == Some(Tag::Article)) {
        return false;
    }
    let mut link = None;
    let mut link_count = 0usize;
    for n in node.descendants() {
        if n.tag() == Some(Tag::A) {
            link = Some(n);
            link_count += 1;
            if link_count == 2 {
                return false;
            }
        }
    }
    if link_count != 1 {
        return false;
    }
    let Some(href) = link
        .and_then(|n| n.as_element())
        .and_then(|e| e.attr("href"))
    else {
        return false;
    };
    let path = href.split('?').next().unwrap_or_default();
    if !["/shop/", "/product/", "/products/", "/buy/"]
        .iter()
        .any(|p| path.contains(p))
    {
        return false;
    }
    let mut previous = node.prev_sibling();
    let mut first = None;
    let mut second = None;
    while let Some(n) = previous {
        previous = n.prev_sibling();
        if n.is_element() {
            if first.is_none() {
                first = Some(n);
            } else {
                second = Some(n);
                break;
            }
        }
    }
    let (Some(e0), Some(e1)) = (first, second) else {
        return false;
    };
    e0.tag() == Some(Tag::P)
        && matches!(e1.tag(), Some(Tag::H2 | Tag::H3 | Tag::H4))
        && !e0.descendants().any(|n| n.tag() == Some(Tag::A))
        && {
            let mut chars = 0usize;
            for d in e0.descendants() {
                if let Some(t) = d.as_text() {
                    chars += t.chars().count();
                    if chars >= 12 {
                        break;
                    }
                }
            }
            chars >= 12
        }
}
