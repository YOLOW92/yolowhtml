//! React 18+ Streaming SSR（`renderToPipeableStream`）的乱序 Suspense 槽位归位。
//!
//! 服务端流式渲染时，React 在原位放 `<template id="B:x"></template>` 和占位骨架（用
//! `<!--$?-->`…`<!--/$-->` 包住），稍后把真正的内容写在文档末尾的 `<div hidden id="S:x">` 里，
//! 浏览器收到后由内联 `$RC("B:x","S:x")` 脚本就地替换。静态抽取器不跑脚本时，正文被锁在
//! `hidden` 里丢失、占位留在原位。本模块按同一协议在扁平 DOM 竞技场里零拷贝重链指针，
//! 把 `<div hidden id="S:x">` 的子节点归位到 `<template id="B:x">` 处。

use std::collections::HashMap;

use crate::Tag;
use crate::dom::{Data, Html, NONE};

impl Html<'_> {
    /// 将 React Streaming SSR 的 `<div hidden id="S:x">` 内容归位到对应的 `<template id="B:x">`。
    /// 返回实际归位的槽位数；普通 HTML 文档不做任何修改。
    pub fn resolve_streaming_slots(&mut self) -> usize {
        let mut templates: Vec<(String, u32)> = Vec::new();
        let mut sources: HashMap<String, u32> = HashMap::new();

        for id in 0..self.nodes.len() {
            let Data::Element {
                tag,
                attrs,
                attrs_len,
                ..
            } = self.nodes[id].data
            else {
                continue;
            };
            if tag != Tag::Template && tag != Tag::Div {
                continue;
            }
            let start = attrs as usize;
            let end = start + attrs_len as usize;
            let mut slot_id: Option<&str> = None;
            let mut has_hidden = false;
            for a in &self.attrs[start..end] {
                let name = self.str(a.name);
                if name == "id" {
                    slot_id = Some(self.str(a.value));
                } else if name == "hidden" {
                    has_hidden = true;
                }
            }
            let Some(raw_id) = slot_id else { continue };
            if tag == Tag::Template
                && let Some(key) = parse_slot_key(raw_id, "B:")
            {
                templates.push((key.to_string(), id as u32));
            } else if tag == Tag::Div
                && has_hidden
                && let Some(key) = parse_slot_key(raw_id, "S:")
            {
                sources.entry(key.to_string()).or_insert(id as u32);
            }
        }

        if templates.is_empty() || sources.is_empty() {
            return 0;
        }

        let mut resolved = 0usize;
        for (key, tmpl) in templates {
            let Some(&src) = sources.get(&key) else {
                continue;
            };
            if self.nodes[tmpl as usize].parent == NONE
                || self.nodes[src as usize].parent == NONE
                || tmpl == src
                || self.is_ancestor(src, tmpl)
                || self.has_template_ancestor(tmpl)
            {
                continue;
            }
            // 移除 <!--$?--> / <!--$!--> 与配对 <!--/$--> 之间的加载骨架（与 React $RC 语义一致）
            self.strip_suspense_fallback(tmpl);
            // 将 src 的全部子节点就地接到 tmpl 之前，再摘除空壳 src 与占位 tmpl
            self.splice_children_before(src, tmpl);
            self.detach(tmpl);
            self.detach(src);
            resolved += 1;
        }
        resolved
    }

    fn is_ancestor(&self, anc: u32, mut node: u32) -> bool {
        while node != NONE {
            if node == anc {
                return true;
            }
            node = self.nodes[node as usize].parent;
        }
        false
    }

    fn has_template_ancestor(&self, node: u32) -> bool {
        let mut cur = self.nodes[node as usize].parent;
        while cur != NONE {
            if matches!(
                self.nodes[cur as usize].data,
                Data::Element {
                    tag: Tag::Template,
                    ..
                }
            ) {
                return true;
            }
            cur = self.nodes[cur as usize].parent;
        }
        false
    }

    /// 若 `tmpl` 紧跟在 `<!--$?-->` 或 `<!--$!-->` 后面且同一父节点下有配对的 `<!--/$-->`，
    /// 则移除中间的 fallback 骨架兄弟节点（保留嵌套边界的配对计数）。
    fn strip_suspense_fallback(&mut self, tmpl: u32) {
        let prev = self.nodes[tmpl as usize].prev;
        let is_suspense_open = prev != NONE
            && matches!(self.nodes[prev as usize].data, Data::Comment(s) if matches!(self.str(s), "$?" | "$!"));
        if !is_suspense_open {
            return;
        }
        let mut cur = self.nodes[tmpl as usize].next;
        let mut depth = 1usize;
        let mut to_remove: Vec<u32> = Vec::new();
        while cur != NONE {
            if let Data::Comment(s) = self.nodes[cur as usize].data {
                match self.str(s) {
                    "$" | "$?" | "$!" => depth += 1,
                    "/$" => {
                        depth -= 1;
                        if depth == 0 {
                            for id in to_remove {
                                self.detach(id);
                            }
                            return;
                        }
                    }
                    _ => {}
                }
            }
            to_remove.push(cur);
            cur = self.nodes[cur as usize].next;
        }
    }

    fn splice_children_before(&mut self, src: u32, before: u32) {
        let first = self.nodes[src as usize].first_child;
        let last = self.nodes[src as usize].last_child;
        if first == NONE {
            return;
        }
        let parent = self.nodes[before as usize].parent;
        if parent == NONE {
            return;
        }
        // 更新所有被移动子节点的 parent 指针
        let mut cur = first;
        while cur != NONE {
            self.nodes[cur as usize].parent = parent;
            cur = self.nodes[cur as usize].next;
        }
        let before_prev = self.nodes[before as usize].prev;
        self.nodes[first as usize].prev = before_prev;
        if before_prev == NONE {
            self.nodes[parent as usize].first_child = first;
        } else {
            self.nodes[before_prev as usize].next = first;
        }
        self.nodes[last as usize].next = before;
        self.nodes[before as usize].prev = last;
        self.nodes[src as usize].first_child = NONE;
        self.nodes[src as usize].last_child = NONE;
    }

    fn detach(&mut self, node: u32) {
        let parent = self.nodes[node as usize].parent;
        if parent == NONE {
            return;
        }
        let prev = self.nodes[node as usize].prev;
        let next = self.nodes[node as usize].next;
        if prev == NONE {
            self.nodes[parent as usize].first_child = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == NONE {
            self.nodes[parent as usize].last_child = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
        let n = &mut self.nodes[node as usize];
        n.parent = NONE;
        n.prev = NONE;
        n.next = NONE;
    }
}

/// React 18+ `formatChunkId` 使用十六进制编号（`B:0`、`B:1a`、`S:0`、`S:1a`）。
fn parse_slot_key<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = id.strip_prefix(prefix)?;
    (!rest.is_empty() && rest.len() <= 16 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(rest)
}

#[cfg(test)]
mod tests {
    use crate::Html;

    #[test]
    fn relocates_react_streaming_slot_and_removes_fallback() {
        let html = r#"<html><body><main><article><h1>Title</h1><!--$?--><template id="B:0"></template><div>Loading paragraph...</div><!--/$--><p>After.</p></article></main><div hidden id="S:0"><p>Real streamed paragraph.</p></div></body></html>"#;
        let mut dom = Html::parse(html);
        assert_eq!(dom.resolve_streaming_slots(), 1);
        let text = dom.body().text();
        assert!(text.contains("Real streamed paragraph."), "{text}");
        assert!(!text.contains("Loading paragraph"), "{text}");
        let pos_title = text.find("Title").unwrap();
        let pos_real = text.find("Real streamed paragraph.").unwrap();
        let pos_after = text.find("After.").unwrap();
        assert!(pos_title < pos_real && pos_real < pos_after, "{text}");
    }

    #[test]
    fn handles_comment_stripped_and_hex_and_nested_slots() {
        let html = r#"<html><body><article><template id="B:a"></template></article><div hidden id="S:a"><p>Outer</p><template id="B:1b"></template></div><div hidden id="S:1b"><p>Inner</p></div></body></html>"#;
        let mut dom = Html::parse(html);
        assert_eq!(dom.resolve_streaming_slots(), 2);
        let text = dom.body().text();
        assert_eq!(text, "OuterInner");
    }

    #[test]
    fn rejects_cycle_and_leaves_unrelated_hidden_divs_alone() {
        let html = r#"<html><body><div hidden id="S:0"><template id="B:0"></template><p>Cycle</p></div><div hidden id="secret"><p>Hidden</p></div></body></html>"#;
        let mut dom = Html::parse(html);
        assert_eq!(dom.resolve_streaming_slots(), 0);
        // Unrelated hidden div still exists in DOM untouched
        assert!(dom.body().text().contains("Hidden"));
    }
}
