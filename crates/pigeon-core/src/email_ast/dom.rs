use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};

use html5ever::buffer_queue::BufferQueue;
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{Tracer, TreeBuilder, TreeBuilderOpts};
use html5ever::{Attribute, LocalName, QualName, TokenizerResult};

pub(crate) const MAX_DOM_DEPTH: usize = 256;
pub(crate) const MAX_DOM_NODES: usize = 524_288;
const UNCAPPED_VERIFY_MAX_DOM_NODES: usize = MAX_DOM_NODES * 2;
const TOKEN_DEPTH_CAP: usize = MAX_DOM_DEPTH - 2;
const MAX_SVG_TEXT_PASSTHROUGH: usize = 2;
const MAX_ACTIVE_FORMATTING: usize = 16;
const MAX_ACTIVE_FORMATTING_PER_TAG: usize = 3;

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
    pub depth: u16,
}

#[derive(Debug, Clone)]
pub(crate) struct ArenaDom {
    pub nodes: Vec<DomNode>,
    pub truncated: bool,
}

impl ArenaDom {
    pub(crate) fn parse(html: &str) -> Self {
        Self::parse_with_scripting(html, true)
    }

    pub(crate) fn parse_with_scripting(html: &str, scripting_enabled: bool) -> Self {
        Self::parse_internal(
            html,
            scripting_enabled,
            Some(TOKEN_DEPTH_CAP),
            MAX_DOM_NODES,
        )
    }

    pub(crate) fn parse_with_scripting_uncapped(html: &str, scripting_enabled: bool) -> Self {
        Self::parse_internal(html, scripting_enabled, None, UNCAPPED_VERIFY_MAX_DOM_NODES)
    }

    pub(crate) fn parse_fragment_no_script(html: &str) -> Self {
        let sink = ArenaTreeSink::new(Some(MAX_DOM_DEPTH as u16), MAX_DOM_NODES);
        let context_elem = sink.create_element(
            QualName::new(None, html5ever::ns!(html), LocalName::from("div")),
            Vec::new(),
            ElementFlags::default(),
        );
        let tree_builder = TreeBuilder::new_for_fragment(
            sink,
            context_elem,
            None,
            TreeBuilderOpts {
                scripting_enabled: false,
                ..TreeBuilderOpts::default()
            },
        );
        let capped = DepthCappedTokenSink::new(tree_builder, Some(TOKEN_DEPTH_CAP), false);
        let tokenizer = Tokenizer::new(capped, TokenizerOpts::default());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(html));
        while !matches!(tokenizer.feed(&input), TokenizerResult::Done) {}
        tokenizer.end();
        tokenizer.sink.inner.sink.finish()
    }

    fn parse_internal(
        html: &str,
        scripting_enabled: bool,
        depth_cap: Option<usize>,
        max_nodes: usize,
    ) -> Self {
        let sink = ArenaTreeSink::new(depth_cap.map(|_| MAX_DOM_DEPTH as u16), max_nodes);
        let tree_builder = TreeBuilder::new(
            sink,
            TreeBuilderOpts {
                scripting_enabled,
                ..TreeBuilderOpts::default()
            },
        );
        let capped = DepthCappedTokenSink::new(tree_builder, depth_cap, scripting_enabled);
        let tokenizer = Tokenizer::new(capped, TokenizerOpts::default());
        let input = BufferQueue::default();
        input.push_back(StrTendril::from(html));
        while !matches!(tokenizer.feed(&input), TokenizerResult::Done) {}
        tokenizer.end();
        tokenizer.sink.inner.sink.finish()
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
        let preserve_newlines = matches!(self.tag_name(id), Some("pre" | "code"));
        let mut out = String::new();
        self.collect_plain_text_into(id, preserve_newlines, &mut out);
        if !preserve_newlines {
            while out.ends_with([' ', '\n']) {
                out.pop();
            }
        }
        out
    }

    fn collect_plain_text_into(&self, root: usize, root_preserve: bool, out: &mut String) {
        enum Step {
            Enter {
                id: usize,
                preserve_newlines: bool,
            },
            TrChild {
                id: usize,
                preserve_newlines: bool,
                tr_idx: usize,
            },
            FinishTrCell {
                before_len: usize,
                tr_idx: usize,
            },
            LeaveTr,
            BlockNewline,
        }

        let mut stack = vec![Step::Enter {
            id: root,
            preserve_newlines: root_preserve,
        }];
        let mut tr_wrote_cell: Vec<bool> = Vec::new();

        while let Some(step) = stack.pop() {
            match step {
                Step::BlockNewline => push_block_newline(out),
                Step::LeaveTr => {
                    tr_wrote_cell.pop();
                }
                Step::FinishTrCell { before_len, tr_idx } => {
                    if out.len() > before_len
                        && let Some(flag) = tr_wrote_cell.get_mut(tr_idx)
                    {
                        *flag = true;
                    }
                }
                Step::TrChild {
                    id,
                    preserve_newlines,
                    tr_idx,
                } => {
                    if let DomNodeKind::Text(t) = &self.nodes[id].kind
                        && t.trim().is_empty()
                    {
                        continue;
                    }
                    let is_cell = matches!(self.tag_name(id), Some("td" | "th"));
                    if is_cell
                        && tr_wrote_cell.get(tr_idx).copied().unwrap_or(false)
                        && !out.is_empty()
                        && !out.ends_with([' ', '\t', '\n'])
                    {
                        out.push(' ');
                    }
                    if is_cell {
                        stack.push(Step::FinishTrCell {
                            before_len: out.len(),
                            tr_idx,
                        });
                    }
                    stack.push(Step::Enter {
                        id,
                        preserve_newlines,
                    });
                }
                Step::Enter {
                    id,
                    preserve_newlines,
                } => match &self.nodes[id].kind {
                    DomNodeKind::Text(t) => {
                        if preserve_newlines {
                            out.push_str(t);
                        } else {
                            push_collapsed_plain_text(t, out);
                        }
                    }
                    DomNodeKind::Comment => {}
                    DomNodeKind::Document => {
                        for &child in self.nodes[id].children.iter().rev() {
                            stack.push(Step::Enter {
                                id: child,
                                preserve_newlines,
                            });
                        }
                    }
                    DomNodeKind::Element(el) => {
                        let tag = el.name.local.as_ref();
                        if tag == "br" {
                            while out.ends_with(' ') {
                                out.pop();
                            }
                            out.push('\n');
                            continue;
                        }
                        let child_preserve = preserve_newlines || matches!(tag, "pre" | "code");
                        let is_block = !preserve_newlines
                            && matches!(
                                tag,
                                "p" | "div"
                                    | "li"
                                    | "tr"
                                    | "h1"
                                    | "h2"
                                    | "h3"
                                    | "h4"
                                    | "h5"
                                    | "h6"
                                    | "blockquote"
                                    | "hr"
                            );
                        if is_block {
                            push_block_newline(out);
                            stack.push(Step::BlockNewline);
                        }
                        if tag == "tr" {
                            let tr_idx = tr_wrote_cell.len();
                            tr_wrote_cell.push(false);
                            stack.push(Step::LeaveTr);
                            for &child in self.nodes[id].children.iter().rev() {
                                stack.push(Step::TrChild {
                                    id: child,
                                    preserve_newlines: child_preserve,
                                    tr_idx,
                                });
                            }
                        } else {
                            for &child in self.nodes[id].children.iter().rev() {
                                stack.push(Step::Enter {
                                    id: child,
                                    preserve_newlines: child_preserve,
                                });
                            }
                        }
                    }
                },
            }
        }
    }

    fn find_element(&self, root: usize, target_tag: &str) -> Option<usize> {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if self.tag_name(id) == Some(target_tag) {
                return Some(id);
            }
            for &child in self.nodes[id].children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }
}

pub(crate) fn flatten_html_if_deep(html: &str) -> Cow<'_, str> {
    if !may_exceed_nesting_limit(html, TOKEN_DEPTH_CAP) {
        return Cow::Borrowed(html);
    }

    let dom = ArenaDom::parse_with_scripting(html, false);
    let body = dom.body_or_root();
    let mut out = String::with_capacity(html.len().min(64 * 1024));
    serialize_html_children(&dom, body, &mut out);
    Cow::Owned(out)
}

fn may_exceed_nesting_limit(html: &str, limit: usize) -> bool {
    let threshold = limit.saturating_sub(8);
    html.as_bytes()
        .windows(2)
        .filter(|w| w[0] == b'<' && w[1].is_ascii_alphabetic())
        .take(threshold + 1)
        .count()
        > threshold
}

fn serialize_html_children(dom: &ArenaDom, root: usize, out: &mut String) {
    enum Step<'a> {
        Enter(usize),
        Close(&'a str),
    }

    let mut stack: Vec<Step<'_>> = dom
        .node(root)
        .children
        .iter()
        .rev()
        .map(|&id| Step::Enter(id))
        .collect();

    while let Some(step) = stack.pop() {
        match step {
            Step::Close(tag) => {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            Step::Enter(id) => match &dom.node(id).kind {
                DomNodeKind::Text(text) => {
                    for ch in text.chars() {
                        match ch {
                            '&' => out.push_str("&amp;"),
                            '<' => out.push_str("&lt;"),
                            '>' => out.push_str("&gt;"),
                            _ => out.push(ch),
                        }
                    }
                }
                DomNodeKind::Comment => {}
                DomNodeKind::Document => {
                    for &child in dom.node(id).children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
                DomNodeKind::Element(el) => {
                    let tag = el.name.local.as_ref();
                    if matches!(tag, "script" | "style" | "iframe" | "title" | "noscript") {
                        continue;
                    }
                    if matches!(
                        tag,
                        "xmp" | "plaintext" | "noembed" | "noframes" | "textarea"
                    ) {
                        for &child in dom.node(id).children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                        continue;
                    }
                    out.push('<');
                    out.push_str(tag);
                    for (name, value) in &el.attrs {
                        out.push(' ');
                        out.push_str(name);
                        out.push_str("=\"");
                        for ch in value.chars() {
                            match ch {
                                '&' => out.push_str("&amp;"),
                                '"' => out.push_str("&quot;"),
                                '<' => out.push_str("&lt;"),
                                '>' => out.push_str("&gt;"),
                                _ => out.push(ch),
                            }
                        }
                        out.push('"');
                    }
                    out.push('>');
                    if !is_html_void_tag(tag) {
                        stack.push(Step::Close(tag));
                        for &child in dom.node(id).children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                }
            },
        }
    }
}

fn push_block_newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_collapsed_plain_text(raw: &str, out: &mut String) {
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    if pending_space && !out.is_empty() && !out.ends_with([' ', '\n']) {
        out.push(' ');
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
    let mut stack = vec![(root, 0usize)];
    while let Some((id, current_depth)) = stack.pop() {
        let is_table = dom.tag_name(id) == Some("table");
        let next_depth = if is_table {
            let depth = current_depth + 1;
            stats.max_table_depth = stats.max_table_depth.max(depth);
            inspect_table_layout(dom, id, depth, &mut stats);
            depth
        } else {
            current_depth
        };

        for &child in dom.node(id).children.iter().rev() {
            stack.push((child, next_depth));
        }
    }
    stats
}

fn inspect_table_layout(
    dom: &ArenaDom,
    table_id: usize,
    depth: usize,
    stats: &mut TableComplexity,
) {
    let rows = direct_table_rows(dom, table_id);
    for row_id in rows {
        let cells = direct_row_cells(dom, row_id);
        let mut rich_cells = 0usize;
        let mut interactive_or_rich_cells = 0usize;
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
                interactive_or_rich_cells += 1;
            } else if contains_link_descendant(dom, cell_id) {
                interactive_or_rich_cells += 1;
            }
        }
        if cells.len() >= 2 && (rich_cells >= 2 || (depth >= 2 && interactive_or_rich_cells >= 1)) {
            stats.has_multi_column_layout_table = true;
        }
    }
}

fn contains_link_descendant(dom: &ArenaDom, root: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("a") && dom.attr(id, "href").is_some() {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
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

fn contains_layout_descendant(dom: &ArenaDom, root: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(id) = stack.pop() {
        if matches!(
            dom.tag_name(id),
            Some("table" | "img" | "h1" | "h2" | "h3" | "div" | "ul" | "ol")
        ) {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
}

struct ArenaTreeSink {
    nodes: RefCell<Vec<DomNode>>,
    last_inserted_depth: Cell<Option<u16>>,
    depth_cap: Option<u16>,
    max_nodes: usize,
    truncated: Cell<bool>,
}

impl ArenaTreeSink {
    fn new(depth_cap: Option<u16>, max_nodes: usize) -> Self {
        let doc = DomNode {
            kind: DomNodeKind::Document,
            parent: None,
            children: Vec::new(),
            template_contents: None,
            depth: 0,
        };
        Self {
            nodes: RefCell::new(vec![doc]),
            last_inserted_depth: Cell::new(None),
            depth_cap,
            max_nodes,
            truncated: Cell::new(false),
        }
    }

    fn is_node_budget_exhausted(&self) -> bool {
        let reserve = if self.depth_cap.is_some() {
            MAX_DOM_DEPTH
        } else {
            0
        };
        self.nodes.borrow().len().saturating_add(reserve) >= self.max_nodes
    }

    fn mark_truncated(&self) {
        self.truncated.set(true);
    }

    fn clear_last_inserted_depth(&self) {
        self.last_inserted_depth.set(None);
    }

    fn take_last_inserted_depth(&self) -> Option<u16> {
        self.last_inserted_depth.take()
    }

    fn alloc(&self, kind: DomNodeKind, template_contents: Option<usize>) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        if id >= self.max_nodes {
            self.truncated.set(true);
        }
        nodes.push(DomNode {
            kind,
            parent: None,
            children: Vec::new(),
            template_contents,
            depth: 0,
        });
        id
    }

    fn detach_node(&self, nodes: &mut [DomNode], target: usize) {
        if let Some(old_parent) = nodes[target].parent.take() {
            nodes[old_parent].children.retain(|&c| c != target);
        }
    }

    fn resolve_parent(&self, nodes: &[DomNode], mut parent: usize) -> usize {
        let Some(limit) = self.depth_cap else {
            return parent;
        };
        while nodes[parent].depth >= limit {
            match nodes[parent].parent {
                Some(grandparent) => parent = grandparent,
                None => break,
            }
        }
        parent
    }
}

fn update_subtree_depths(nodes: &mut [DomNode], root: usize, depth_cap: u16) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let child_depth = nodes[id].depth.saturating_add(1).min(depth_cap);
        let children = nodes[id].children.clone();
        for child in children {
            if nodes[child].depth != child_depth {
                nodes[child].depth = child_depth;
                if !nodes[child].children.is_empty() {
                    stack.push(child);
                }
            }
        }
    }
}

impl TreeSink for ArenaTreeSink {
    type Handle = usize;
    type Output = ArenaDom;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Self::Output {
        ArenaDom {
            nodes: self.nodes.into_inner(),
            truncated: self.truncated.get(),
        }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let target = *target;
        Ref::map(self.nodes.borrow(), |nodes| match &nodes[target].kind {
            DomNodeKind::Element(el) => &el.name,
            _ => unreachable!("html5ever only requests elem_name for elements"),
        })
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
            .map(|a| (format_attr_name(&a.name), a.value.to_string()))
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
                let target_parent = *parent;
                if let Some(&last) = nodes[target_parent].children.last()
                    && let DomNodeKind::Text(existing) = &mut nodes[last].kind
                {
                    existing.push_str(&text);
                    return;
                }
                if nodes.len() >= self.max_nodes {
                    self.truncated.set(true);
                    return;
                }
                let child_depth = nodes[target_parent].depth.saturating_add(1);
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: DomNodeKind::Text(text.to_string()),
                    parent: Some(target_parent),
                    children: Vec::new(),
                    template_contents: None,
                    depth: child_depth,
                });
                nodes[target_parent].children.push(id);
            }
            NodeOrText::AppendNode(node_id) => {
                let target_parent = self.resolve_parent(&nodes, *parent);
                self.detach_node(&mut nodes, node_id);
                let child_depth = nodes[target_parent].depth.saturating_add(1);
                nodes[node_id].parent = Some(target_parent);
                nodes[node_id].depth = child_depth;
                if let Some(limit) = self.depth_cap
                    && !nodes[node_id].children.is_empty()
                {
                    update_subtree_depths(&mut nodes, node_id, limit);
                }
                nodes[target_parent].children.push(node_id);
                self.last_inserted_depth.set(Some(child_depth));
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
        let Some(pos) = nodes[parent].children.iter().rposition(|&c| c == *sibling) else {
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
                if nodes.len() >= self.max_nodes {
                    self.truncated.set(true);
                    return;
                }
                let child_depth = nodes[parent].depth.saturating_add(1);
                let id = nodes.len();
                nodes.push(DomNode {
                    kind: DomNodeKind::Text(text.to_string()),
                    parent: Some(parent),
                    children: Vec::new(),
                    template_contents: None,
                    depth: child_depth,
                });
                nodes[parent].children.insert(pos, id);
            }
            NodeOrText::AppendNode(node_id) => {
                let target_parent = self.resolve_parent(&nodes, parent);
                self.detach_node(&mut nodes, node_id);
                let child_depth = nodes[target_parent].depth.saturating_add(1);
                nodes[node_id].parent = Some(target_parent);
                nodes[node_id].depth = child_depth;
                if let Some(limit) = self.depth_cap
                    && !nodes[node_id].children.is_empty()
                {
                    update_subtree_depths(&mut nodes, node_id, limit);
                }
                if target_parent == parent {
                    let insert_pos = nodes[parent]
                        .children
                        .iter()
                        .rposition(|&c| c == *sibling)
                        .unwrap_or(nodes[parent].children.len());
                    nodes[parent].children.insert(insert_pos, node_id);
                } else {
                    nodes[target_parent].children.push(node_id);
                }
                self.last_inserted_depth.set(Some(child_depth));
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let DomNodeKind::Element(el) = &mut nodes[*target].kind {
            for attr in attrs {
                let name = format_attr_name(&attr.name);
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
        let target_parent = self.resolve_parent(&nodes, *new_parent);
        let child_depth = nodes[target_parent].depth.saturating_add(1);
        let moved = std::mem::take(&mut nodes[*node].children);
        for child in moved {
            nodes[child].parent = Some(target_parent);
            nodes[child].depth = child_depth;
            if let Some(limit) = self.depth_cap
                && !nodes[child].children.is_empty()
            {
                update_subtree_depths(&mut nodes, child, limit);
            }
            nodes[target_parent].children.push(child);
        }
    }
}

enum FormattingEntry {
    Tag(LocalName),
    Dropped(LocalName, usize),
    Marker(LocalName),
    Table,
}

struct DepthCappedTokenSink {
    inner: TreeBuilder<usize, ArenaTreeSink>,
    depth_cap: Option<usize>,
    scripting_enabled: bool,
    in_tree_builder_text_mode: Cell<bool>,
    active_formatting: RefCell<Vec<FormattingEntry>>,
    estimated_depth: Cell<usize>,
    needs_depth_refresh: Cell<bool>,
    suppressed_tags: RefCell<Vec<LocalName>>,
    suppressed_svg_count: Cell<usize>,
    passthrough_tags: RefCell<Vec<LocalName>>,
}

impl DepthCappedTokenSink {
    fn new(
        inner: TreeBuilder<usize, ArenaTreeSink>,
        depth_cap: Option<usize>,
        scripting_enabled: bool,
    ) -> Self {
        Self {
            inner,
            depth_cap,
            scripting_enabled,
            in_tree_builder_text_mode: Cell::new(false),
            active_formatting: RefCell::new(Vec::new()),
            estimated_depth: Cell::new(0),
            needs_depth_refresh: Cell::new(false),
            suppressed_tags: RefCell::new(Vec::new()),
            suppressed_svg_count: Cell::new(0),
            passthrough_tags: RefCell::new(Vec::new()),
        }
    }

    fn active_formatting_tag_count(&self) -> usize {
        self.active_formatting
            .borrow()
            .iter()
            .filter(|entry| matches!(entry, FormattingEntry::Tag(_)))
            .count()
    }

    fn active_formatting_same_tag_count(&self, name: &LocalName) -> usize {
        let active = self.active_formatting.borrow();
        let mut count = 0usize;
        for entry in active.iter().rev() {
            match entry {
                FormattingEntry::Tag(tag) if tag == name => count += 1,
                FormattingEntry::Marker(_) | FormattingEntry::Table => break,
                FormattingEntry::Tag(_) | FormattingEntry::Dropped(_, _) => {}
            }
        }
        count
    }

    fn record_dropped_formatting_tag(&self, name: &LocalName) {
        let mut active = self.active_formatting.borrow_mut();
        for entry in active.iter_mut().rev() {
            match entry {
                FormattingEntry::Dropped(tag, count) if tag == name => {
                    *count = count.saturating_add(1);
                    return;
                }
                FormattingEntry::Marker(_) | FormattingEntry::Table => break,
                FormattingEntry::Tag(_) | FormattingEntry::Dropped(_, _) => {}
            }
        }
        active.push(FormattingEntry::Dropped(name.clone(), 1));
    }

    fn consume_dropped_formatting_tag(&self, name: &LocalName) -> bool {
        let mut active = self.active_formatting.borrow_mut();
        for idx in (0..active.len()).rev() {
            match &mut active[idx] {
                FormattingEntry::Dropped(tag, count) if tag == name => {
                    *count -= 1;
                    if *count == 0 {
                        active.remove(idx);
                    }
                    return true;
                }
                FormattingEntry::Marker(_) | FormattingEntry::Table => return false,
                FormattingEntry::Tag(_) | FormattingEntry::Dropped(_, _) => {}
            }
        }
        false
    }

    fn pop_formatting_tag(&self, name: &LocalName) {
        let mut active = self.active_formatting.borrow_mut();
        for idx in (0..active.len()).rev() {
            match &active[idx] {
                FormattingEntry::Tag(tag) if tag == name => {
                    active.remove(idx);
                    return;
                }
                FormattingEntry::Marker(_) | FormattingEntry::Table => return,
                FormattingEntry::Tag(_) | FormattingEntry::Dropped(_, _) => {}
            }
        }
    }

    fn clear_formatting_to_marker(&self, target: &str) {
        let mut active = self.active_formatting.borrow_mut();
        let stop_at_table = matches!(target, "td" | "th" | "caption");
        for idx in (0..active.len()).rev() {
            match &active[idx] {
                FormattingEntry::Marker(marker) if &**marker == target => {
                    active.truncate(idx);
                    return;
                }
                FormattingEntry::Table if stop_at_table => return,
                _ => {}
            }
        }
    }

    fn clear_table_cell_markers(&self) {
        let mut active = self.active_formatting.borrow_mut();
        let Some(table_idx) = active
            .iter()
            .rposition(|entry| matches!(entry, FormattingEntry::Table))
        else {
            return;
        };
        let table_start = table_idx + 1;
        if let Some(rel) = active[table_start..].iter().position(|entry| {
            matches!(
                entry,
                FormattingEntry::Marker(m) if matches!(&**m, "td" | "th" | "caption")
            )
        }) {
            active.truncate(table_start + rel);
        }
    }

    fn close_table_scope(&self) {
        self.clear_table_cell_markers();
        let mut active = self.active_formatting.borrow_mut();
        if let Some(idx) = active
            .iter()
            .rposition(|entry| matches!(entry, FormattingEntry::Table))
        {
            active.remove(idx);
        }
    }

    fn record_inserted_formatting_state(&self, name: &LocalName) {
        match &**name {
            "table" => {
                let mut active = self.active_formatting.borrow_mut();
                if let Some(prev_table) = active
                    .iter()
                    .rposition(|entry| matches!(entry, FormattingEntry::Table))
                    && !active[prev_table + 1..]
                        .iter()
                        .any(|entry| matches!(entry, FormattingEntry::Marker(_)))
                {
                    active.remove(prev_table);
                }
                active.push(FormattingEntry::Table);
            }
            "td" | "th" | "caption" => {
                self.clear_table_cell_markers();
                self.active_formatting
                    .borrow_mut()
                    .push(FormattingEntry::Marker(name.clone()));
            }
            "tr" | "tbody" | "thead" | "tfoot" => {
                self.clear_table_cell_markers();
            }
            "applet" | "marquee" | "object" | "template" => {
                self.active_formatting
                    .borrow_mut()
                    .push(FormattingEntry::Marker(name.clone()));
            }
            _ if is_stackable_html_formatting_tag(name) => {
                self.active_formatting
                    .borrow_mut()
                    .push(FormattingEntry::Tag(name.clone()));
            }
            _ => {}
        }
    }

    fn update_formatting_state_for_end_tag(&self, name: &LocalName) {
        match &**name {
            "table" => self.close_table_scope(),
            "tr" | "tbody" | "thead" | "tfoot" => self.clear_table_cell_markers(),
            "td" | "th" | "caption" | "applet" | "marquee" | "object" | "template" => {
                self.clear_formatting_to_marker(name);
            }
            _ if is_stackable_html_formatting_tag(name) => self.pop_formatting_tag(name),
            _ => {}
        }
    }

    fn forward_to_inner(&self, token: Token, line_number: u64) -> TokenSinkResult<usize> {
        let res = self.inner.process_token(token, line_number);
        if matches!(res, TokenSinkResult::RawData(_)) {
            self.in_tree_builder_text_mode.set(true);
        }
        res
    }

    fn refresh_depth_if_needed(&self) {
        if !self.needs_depth_refresh.replace(false) {
            return;
        }
        struct DepthTracer<'a> {
            nodes: &'a [DomNode],
            max_depth: Cell<usize>,
            handle_count: Cell<usize>,
        }
        impl Tracer for DepthTracer<'_> {
            type Handle = usize;

            fn trace_handle(&self, node: &usize) {
                self.handle_count.set(self.handle_count.get() + 1);
                let d = self.nodes[*node].depth as usize;
                if d > self.max_depth.get() {
                    self.max_depth.set(d);
                }
            }
        }

        let nodes = self.inner.sink.nodes.borrow();
        let tracer = DepthTracer {
            nodes: &nodes,
            max_depth: Cell::new(0),
            handle_count: Cell::new(0),
        };
        self.inner.trace_handles(&tracer);
        let effective = tracer
            .max_depth
            .get()
            .max(tracer.handle_count.get().saturating_sub(4));
        self.estimated_depth.set(effective);
    }

    fn push_suppressed(&self, name: LocalName) {
        if &*name == "svg" {
            self.suppressed_svg_count
                .set(self.suppressed_svg_count.get() + 1);
        }
        self.suppressed_tags.borrow_mut().push(name);
    }

    fn pop_suppressed_for_end_tag(&self, name: &LocalName, in_foreign: bool) -> bool {
        let mut suppressed = self.suppressed_tags.borrow_mut();

        if matches!(&**name, "body" | "html") {
            suppressed.clear();
            self.suppressed_svg_count.set(0);
            self.passthrough_tags.borrow_mut().clear();
            return false;
        }

        if in_foreign && &**name == "svg" && self.suppressed_svg_count.get() == 0 {
            suppressed.clear();
            self.passthrough_tags.borrow_mut().clear();
            return false;
        }

        if suppressed.last() == Some(name) {
            if let Some(popped) = suppressed.pop()
                && &*popped == "svg"
            {
                self.suppressed_svg_count
                    .set(self.suppressed_svg_count.get().saturating_sub(1));
            }
            return true;
        }

        let mut passthrough = self.passthrough_tags.borrow_mut();
        if passthrough.last() == Some(name) {
            passthrough.pop();
            return false;
        }
        drop(passthrough);

        if suppressed.is_empty() {
            return false;
        }

        let search_start = suppressed.len().saturating_sub(16);
        if let Some(rel_idx) = suppressed[search_start..].iter().rposition(|t| t == name) {
            let cut = search_start + rel_idx;
            for popped in suppressed.drain(cut..) {
                if &*popped == "svg" {
                    self.suppressed_svg_count
                        .set(self.suppressed_svg_count.get().saturating_sub(1));
                }
            }
            return true;
        }

        if let Some(popped) = suppressed.pop()
            && &*popped == "svg"
        {
            self.suppressed_svg_count
                .set(self.suppressed_svg_count.get().saturating_sub(1));
        }
        true
    }
}

impl TokenSink for DepthCappedTokenSink {
    type Handle = usize;

    fn process_token(&self, token: Token, line_number: u64) -> TokenSinkResult<Self::Handle> {
        // html5ever's TreeBuilder panics if it stays in Text insertion mode after the tokenizer
        // exits raw-text state on the matching end tag, so always forward end tags and EOF while
        // Text mode is active regardless of suppressed_tags or node budget.
        if self.in_tree_builder_text_mode.get() {
            return match &token {
                Token::TagToken(tag) if matches!(tag.kind, TagKind::EndTag) => {
                    self.in_tree_builder_text_mode.set(false);
                    self.inner.process_token(token, line_number)
                }
                Token::EOFToken => {
                    self.in_tree_builder_text_mode.set(false);
                    self.inner.process_token(token, line_number)
                }
                _ => {
                    if self.inner.sink.is_node_budget_exhausted() {
                        self.inner.sink.mark_truncated();
                        TokenSinkResult::Continue
                    } else {
                        self.inner.process_token(token, line_number)
                    }
                }
            };
        }

        if self.inner.sink.is_node_budget_exhausted() {
            self.inner.sink.mark_truncated();
            return if matches!(token, Token::EOFToken) {
                self.inner.process_token(token, line_number)
            } else {
                TokenSinkResult::Continue
            };
        }

        let Some(depth_cap) = self.depth_cap else {
            return self.forward_to_inner(token, line_number);
        };

        let Token::TagToken(ref tag) = token else {
            return self.forward_to_inner(token, line_number);
        };

        let in_foreign = self
            .inner
            .adjusted_current_node_present_but_not_in_html_namespace();

        match tag.kind {
            TagKind::EndTag => {
                if self.pop_suppressed_for_end_tag(&tag.name, in_foreign) {
                    return TokenSinkResult::Continue;
                }
                if !in_foreign {
                    if is_stackable_html_formatting_tag(&tag.name)
                        && self.consume_dropped_formatting_tag(&tag.name)
                    {
                        return TokenSinkResult::Continue;
                    }
                    self.update_formatting_state_for_end_tag(&tag.name);
                }
                if self.estimated_depth.get() >= depth_cap {
                    self.needs_depth_refresh.set(true);
                } else {
                    self.estimated_depth
                        .set(self.estimated_depth.get().saturating_sub(1));
                }
                self.forward_to_inner(token, line_number)
            }
            TagKind::StartTag => {
                if ((in_foreign || matches!(&*tag.name, "svg" | "math")) && tag.self_closing)
                    || (!in_foreign && is_html_void_tag(&tag.name))
                {
                    return self.forward_to_inner(token, line_number);
                }

                if !in_foreign
                    && (is_html_raw_text_or_rcdata_tag(&tag.name)
                        || (self.scripting_enabled && &*tag.name == "noscript"))
                {
                    return self.forward_to_inner(token, line_number);
                }

                self.refresh_depth_if_needed();

                if self.estimated_depth.get() >= depth_cap
                    || !self.suppressed_tags.borrow().is_empty()
                {
                    if in_foreign
                        && matches!(&*tag.name, "text" | "tspan")
                        && self.passthrough_tags.borrow().len() < MAX_SVG_TEXT_PASSTHROUGH
                    {
                        self.passthrough_tags.borrow_mut().push(tag.name.clone());
                        return self.forward_to_inner(token, line_number);
                    }
                    self.push_suppressed(tag.name.clone());
                    return TokenSinkResult::Continue;
                }

                let checks_formatting_cap = is_stackable_html_formatting_tag(&tag.name)
                    && (!in_foreign || is_foreign_formatting_breakout(tag));
                if checks_formatting_cap
                    && (self.active_formatting_tag_count() >= MAX_ACTIVE_FORMATTING
                        || self.active_formatting_same_tag_count(&tag.name)
                            >= MAX_ACTIVE_FORMATTING_PER_TAG)
                {
                    if !in_foreign {
                        self.record_dropped_formatting_tag(&tag.name);
                    }
                    return TokenSinkResult::Continue;
                }

                let tag_name = tag.name.clone();
                self.inner.sink.clear_last_inserted_depth();
                let res = self.forward_to_inner(token, line_number);
                if let Some(depth) = self.inner.sink.take_last_inserted_depth() {
                    self.estimated_depth.set(depth as usize);
                    if !self.adjusted_current_node_present_but_not_in_html_namespace() {
                        self.record_inserted_formatting_state(&tag_name);
                    }
                }
                res
            }
        }
    }

    fn end(&self) {
        self.inner.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.inner
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

fn is_html_void_tag(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_foreign_formatting_breakout(tag: &html5ever::tokenizer::Tag) -> bool {
    if &*tag.name == "font" {
        tag.attrs
            .iter()
            .any(|attr| matches!(&*attr.name.local, "color" | "face" | "size"))
    } else {
        true
    }
}

fn is_stackable_html_formatting_tag(name: &str) -> bool {
    matches!(
        name,
        "b" | "big"
            | "code"
            | "em"
            | "font"
            | "i"
            | "nobr"
            | "s"
            | "small"
            | "strike"
            | "strong"
            | "tt"
            | "u"
    )
}

fn is_html_raw_text_or_rcdata_tag(name: &str) -> bool {
    matches!(
        name,
        "iframe"
            | "noembed"
            | "noframes"
            | "plaintext"
            | "script"
            | "style"
            | "textarea"
            | "title"
            | "xmp"
    )
}

fn format_attr_name(name: &QualName) -> String {
    match &name.prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}:{}", name.local),
        _ => name.local.to_string(),
    }
}
