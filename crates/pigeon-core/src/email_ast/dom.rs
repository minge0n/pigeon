use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};

use html5ever::buffer_queue::BufferQueue;
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{Tracer, TreeBuilder, TreeBuilderOpts};
use html5ever::{Attribute, LocalName, QualName, TokenizerResult};

pub(crate) const MAX_DOM_DEPTH: usize = 256;
const TOKEN_DEPTH_CAP: usize = MAX_DOM_DEPTH - 2;
const MAX_SVG_TEXT_PASSTHROUGH: usize = 2;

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
}

impl ArenaDom {
    pub(crate) fn parse(html: &str) -> Self {
        Self::parse_with_scripting(html, true)
    }

    pub(crate) fn parse_with_scripting(html: &str, scripting_enabled: bool) -> Self {
        let sink = ArenaTreeSink::new();
        let tree_builder = TreeBuilder::new(
            sink,
            TreeBuilderOpts {
                scripting_enabled,
                ..TreeBuilderOpts::default()
            },
        );
        let capped = DepthCappedTokenSink::new(tree_builder);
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
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'<'
            && let Some(&next) = bytes.get(idx + 1)
        {
            if next == b'/' {
                depth = depth.saturating_sub(1);
                idx += 2;
                continue;
            }
            if next.is_ascii_alphabetic() {
                depth += 1;
                if depth >= limit {
                    return true;
                }
                idx += 2;
                continue;
            }
        }
        idx += 1;
    }
    false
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
}

impl ArenaTreeSink {
    fn new() -> Self {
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
        }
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
}

fn capped_parent(nodes: &[DomNode], mut parent: usize) -> usize {
    while nodes[parent].depth as usize >= MAX_DOM_DEPTH {
        match nodes[parent].parent {
            Some(grandparent) => parent = grandparent,
            None => break,
        }
    }
    parent
}

fn update_subtree_depths(nodes: &mut [DomNode], root: usize) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let child_depth = nodes[id].depth.saturating_add(1).min(MAX_DOM_DEPTH as u16);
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
                let target_parent = capped_parent(&nodes, *parent);
                self.detach_node(&mut nodes, node_id);
                let child_depth = nodes[target_parent].depth.saturating_add(1);
                nodes[node_id].parent = Some(target_parent);
                nodes[node_id].depth = child_depth;
                if !nodes[node_id].children.is_empty() {
                    update_subtree_depths(&mut nodes, node_id);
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
                let target_parent = capped_parent(&nodes, parent);
                self.detach_node(&mut nodes, node_id);
                let child_depth = nodes[target_parent].depth.saturating_add(1);
                nodes[node_id].parent = Some(target_parent);
                nodes[node_id].depth = child_depth;
                if !nodes[node_id].children.is_empty() {
                    update_subtree_depths(&mut nodes, node_id);
                }
                if target_parent == parent {
                    let insert_pos = nodes[parent]
                        .children
                        .iter()
                        .position(|&c| c == *sibling)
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
        let target_parent = capped_parent(&nodes, *new_parent);
        let child_depth = nodes[target_parent].depth.saturating_add(1);
        let moved = std::mem::take(&mut nodes[*node].children);
        for child in moved {
            nodes[child].parent = Some(target_parent);
            nodes[child].depth = child_depth;
            if !nodes[child].children.is_empty() {
                update_subtree_depths(&mut nodes, child);
            }
            nodes[target_parent].children.push(child);
        }
    }
}

struct DepthCappedTokenSink {
    inner: TreeBuilder<usize, ArenaTreeSink>,
    estimated_depth: Cell<usize>,
    needs_depth_refresh: Cell<bool>,
    suppressed_tags: RefCell<Vec<LocalName>>,
    suppressed_svg_count: Cell<usize>,
    passthrough_tags: RefCell<Vec<LocalName>>,
}

impl DepthCappedTokenSink {
    fn new(inner: TreeBuilder<usize, ArenaTreeSink>) -> Self {
        Self {
            inner,
            estimated_depth: Cell::new(0),
            needs_depth_refresh: Cell::new(false),
            suppressed_tags: RefCell::new(Vec::new()),
            suppressed_svg_count: Cell::new(0),
            passthrough_tags: RefCell::new(Vec::new()),
        }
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
        let Token::TagToken(ref tag) = token else {
            return self.inner.process_token(token, line_number);
        };

        let in_foreign = self
            .inner
            .adjusted_current_node_present_but_not_in_html_namespace();

        match tag.kind {
            TagKind::EndTag => {
                if self.pop_suppressed_for_end_tag(&tag.name, in_foreign) {
                    return TokenSinkResult::Continue;
                }
                if self.estimated_depth.get() >= TOKEN_DEPTH_CAP {
                    self.needs_depth_refresh.set(true);
                } else {
                    self.estimated_depth
                        .set(self.estimated_depth.get().saturating_sub(1));
                }
                self.inner.process_token(token, line_number)
            }
            TagKind::StartTag => {
                if ((in_foreign || matches!(&*tag.name, "svg" | "math")) && tag.self_closing)
                    || (!in_foreign && is_html_void_tag(&tag.name))
                {
                    return self.inner.process_token(token, line_number);
                }

                if !in_foreign && is_html_raw_text_or_rcdata_tag(&tag.name) {
                    if !self.suppressed_tags.borrow().is_empty() {
                        self.passthrough_tags.borrow_mut().push(tag.name.clone());
                    }
                    return self.inner.process_token(token, line_number);
                }

                self.refresh_depth_if_needed();

                if self.estimated_depth.get() >= TOKEN_DEPTH_CAP
                    || !self.suppressed_tags.borrow().is_empty()
                {
                    if in_foreign
                        && matches!(&*tag.name, "text" | "tspan")
                        && self.passthrough_tags.borrow().len() < MAX_SVG_TEXT_PASSTHROUGH
                    {
                        self.passthrough_tags.borrow_mut().push(tag.name.clone());
                        return self.inner.process_token(token, line_number);
                    }
                    self.push_suppressed(tag.name.clone());
                    return TokenSinkResult::Continue;
                }

                self.inner.sink.clear_last_inserted_depth();
                let res = self.inner.process_token(token, line_number);
                if let Some(depth) = self.inner.sink.take_last_inserted_depth() {
                    self.estimated_depth.set(depth as usize);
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
