use std::borrow::Cow;
use std::cell::RefCell;

use html5ever::interface::{ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, LocalName, Namespace, ParseOpts, QualName, parse_document};

#[derive(Debug, Clone)]
pub(crate) struct ElementData {
    pub name: QualName,
    pub attrs: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) enum DomNodeKind {
    Document,
    Element(ElementData),
    Text(String),
    Comment,
}

#[derive(Debug, Clone)]
pub(crate) struct DomNode {
    pub kind: DomNodeKind,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub template_contents: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct ArenaDom {
    pub nodes: Vec<DomNode>,
}

impl ArenaDom {
    pub(crate) fn parse(html: &str) -> Self {
        let sink = ArenaTreeSink::new();
        parse_document(sink, ParseOpts::default()).one(html)
    }

    pub(crate) fn node(&self, id: usize) -> &DomNode {
        &self.nodes[id]
    }

    pub(crate) fn body_or_root(&self) -> usize {
        self.find_element(0, "body").unwrap_or(0)
    }

    pub(crate) fn tag_name(&self, id: usize) -> Option<&str> {
        match &self.nodes[id].kind {
            DomNodeKind::Element(el) => Some(el.name.local.as_ref()),
            _ => None,
        }
    }

    pub(crate) fn attr(&self, id: usize, name: &str) -> Option<&str> {
        match &self.nodes[id].kind {
            DomNodeKind::Element(el) => el
                .attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    pub(crate) fn collect_plain_text(&self, id: usize) -> String {
        let mut out = String::new();
        self.collect_plain_text_into(id, &mut out);
        out
    }

    fn collect_plain_text_into(&self, id: usize, out: &mut String) {
        match &self.nodes[id].kind {
            DomNodeKind::Text(t) => out.push_str(t),
            DomNodeKind::Element(el) if &*el.name.local == "br" => out.push('\n'),
            DomNodeKind::Element(_) | DomNodeKind::Document => {
                for &child in &self.nodes[id].children {
                    self.collect_plain_text_into(child, out);
                }
            }
            DomNodeKind::Comment => {}
        }
    }

    fn find_element(&self, id: usize, target_tag: &str) -> Option<usize> {
        if self.tag_name(id) == Some(target_tag) {
            return Some(id);
        }
        for &child in &self.nodes[id].children {
            if let Some(found) = self.find_element(child, target_tag) {
                return Some(found);
            }
        }
        None
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct TableComplexity {
    pub max_table_depth: usize,
    pub has_multi_column_layout_table: bool,
    pub has_complex_spans: bool,
}

pub(crate) fn analyze_table_complexity(dom: &ArenaDom, root: usize) -> TableComplexity {
    let mut stats = TableComplexity::default();
    walk_tables(dom, root, 0, &mut stats);
    stats
}

fn walk_tables(dom: &ArenaDom, id: usize, current_depth: usize, stats: &mut TableComplexity) {
    let is_table = dom.tag_name(id) == Some("table");
    let next_depth = if is_table {
        let depth = current_depth + 1;
        stats.max_table_depth = stats.max_table_depth.max(depth);
        inspect_table_layout(dom, id, stats);
        depth
    } else {
        current_depth
    };

    for &child in &dom.node(id).children {
        walk_tables(dom, child, next_depth, stats);
    }
}

fn inspect_table_layout(dom: &ArenaDom, table_id: usize, stats: &mut TableComplexity) {
    let rows = direct_table_rows(dom, table_id);
    for row_id in rows {
        let cells = direct_row_cells(dom, row_id);
        let mut rich_cells = 0usize;
        for &cell_id in &cells {
            let colspan = dom
                .attr(cell_id, "colspan")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(1);
            let rowspan = dom
                .attr(cell_id, "rowspan")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(1);
            if colspan > 1 || rowspan > 1 {
                stats.has_complex_spans = true;
            }
            if contains_layout_descendant(dom, cell_id) {
                rich_cells += 1;
            }
        }
        if cells.len() >= 2 && rich_cells >= 2 {
            stats.has_multi_column_layout_table = true;
        }
    }
}

pub(crate) fn direct_table_rows(dom: &ArenaDom, table_id: usize) -> Vec<usize> {
    let mut rows = Vec::new();
    for &child in &dom.node(table_id).children {
        match dom.tag_name(child) {
            Some("tr") => rows.push(child),
            Some("thead" | "tbody" | "tfoot") => {
                for &grand in &dom.node(child).children {
                    if dom.tag_name(grand) == Some("tr") {
                        rows.push(grand);
                    }
                }
            }
            _ => {}
        }
    }
    rows
}

pub(crate) fn direct_row_cells(dom: &ArenaDom, row_id: usize) -> Vec<usize> {
    dom.node(row_id)
        .children
        .iter()
        .copied()
        .filter(|&child| matches!(dom.tag_name(child), Some("td" | "th")))
        .collect()
}

fn contains_layout_descendant(dom: &ArenaDom, id: usize) -> bool {
    for &child in &dom.node(id).children {
        if matches!(
            dom.tag_name(child),
            Some("table" | "img" | "h1" | "h2" | "h3" | "div" | "ul" | "ol")
        ) || contains_layout_descendant(dom, child)
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
struct OwnedElemName(QualName);

impl ElemName for OwnedElemName {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

struct ArenaTreeSink {
    nodes: RefCell<Vec<DomNode>>,
}

impl ArenaTreeSink {
    fn new() -> Self {
        let doc = DomNode {
            kind: DomNodeKind::Document,
            parent: None,
            children: Vec::new(),
            template_contents: None,
        };
        Self {
            nodes: RefCell::new(vec![doc]),
        }
    }

    fn alloc(&self, kind: DomNodeKind, template_contents: Option<usize>) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(DomNode {
            kind,
            parent: None,
            children: Vec::new(),
            template_contents,
        });
        id
    }

    fn detach_node(&self, nodes: &mut [DomNode], target: usize) {
        if let Some(old_parent) = nodes[target].parent.take() {
            nodes[old_parent].children.retain(|&c| c != target);
        }
    }
}

impl TreeSink for ArenaTreeSink {
    type Handle = usize;
    type Output = ArenaDom;
    type ElemName<'a> = OwnedElemName;

    fn finish(self) -> Self::Output {
        ArenaDom {
            nodes: self.nodes.into_inner(),
        }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let nodes = self.nodes.borrow();
        match &nodes[*target].kind {
            DomNodeKind::Element(el) => OwnedElemName(el.name.clone()),
            _ => unreachable!("html5ever only requests elem_name for elements"),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let template_contents = if flags.template {
            Some(self.alloc(DomNodeKind::Document, None))
        } else {
            None
        };
        let converted_attrs = attrs
            .into_iter()
            .map(|a| (a.name.local.to_string(), a.value.to_string()))
            .collect();
        self.alloc(
            DomNodeKind::Element(ElementData {
                name,
                attrs: converted_attrs,
            }),
            template_contents,
        )
    }

    fn create_comment(&self, _text: StrTendril) -> Self::Handle {
        self.alloc(DomNodeKind::Comment, None)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.alloc(DomNodeKind::Comment, None)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(&last) = nodes[*parent].children.last()
                    && let DomNodeKind::Text(existing) = &mut nodes[last].kind
                {
                    existing.push_str(&text);
                    return;
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: DomNodeKind::Text(text.to_string()),
                    parent: Some(*parent),
                    children: Vec::new(),
                    template_contents: None,
                });
                nodes[*parent].children.push(id);
            }
            NodeOrText::AppendNode(node_id) => {
                self.detach_node(&mut nodes, node_id);
                nodes[node_id].parent = Some(*parent);
                nodes[*parent].children.push(node_id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        self.nodes.borrow()[*target]
            .template_contents
            .expect("template element must have template contents")
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(parent) = nodes[*sibling].parent else {
            return;
        };
        let Some(pos) = nodes[parent].children.iter().position(|&c| c == *sibling) else {
            return;
        };

        match new_node {
            NodeOrText::AppendText(text) => {
                if pos > 0 {
                    let prev_id = nodes[parent].children[pos - 1];
                    if let DomNodeKind::Text(existing) = &mut nodes[prev_id].kind {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: DomNodeKind::Text(text.to_string()),
                    parent: Some(parent),
                    children: Vec::new(),
                    template_contents: None,
                });
                nodes[parent].children.insert(pos, id);
            }
            NodeOrText::AppendNode(node_id) => {
                self.detach_node(&mut nodes, node_id);
                let insert_pos = nodes[parent]
                    .children
                    .iter()
                    .position(|&c| c == *sibling)
                    .unwrap_or(nodes[parent].children.len());
                nodes[node_id].parent = Some(parent);
                nodes[parent].children.insert(insert_pos, node_id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let DomNodeKind::Element(el) = &mut nodes[*target].kind {
            for attr in attrs {
                let name = attr.name.local.to_string();
                if !el.attrs.iter().any(|(k, _)| k == &name) {
                    el.attrs.push((name, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        self.detach_node(&mut nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let moved = std::mem::take(&mut nodes[*node].children);
        for child in moved {
            nodes[child].parent = Some(*new_parent);
            nodes[*new_parent].children.push(child);
        }
    }
}
