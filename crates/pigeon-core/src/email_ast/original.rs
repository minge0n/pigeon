use std::collections::HashMap;

use super::dom::{ArenaDom, DomNodeKind};
use super::sanitize::{is_tracking_pixel, sanitize_email_html};

const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";
const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const DARK_COLOR_SCHEME_CSS: &str = ":root { color-scheme: light dark; }\n";
const MAX_SVG_USE_ELEMENTS: usize = 32;
const MAX_INLINE_STYLE_CSS_BYTES: usize = 512 * 1024;

const ALLOWED_SVG_CHILD_ELEMENTS: [&str; 30] = [
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "g",
    "defs",
    "lineargradient",
    "radialgradient",
    "stop",
    "clippath",
    "mask",
    "symbol",
    "use",
    "tspan",
    "text",
    "pattern",
    "filter",
    "feblend",
    "fecolormatrix",
    "fecomposite",
    "fedropshadow",
    "feflood",
    "fegaussianblur",
    "feimage",
    "femerge",
    "femergenode",
    "feoffset",
];

const SVG_DEFINITION_CONTAINERS: [&str; 5] = ["defs", "symbol", "pattern", "mask", "clippath"];

const STRIPPED_HTML_ELEMENTS: [&str; 37] = [
    "script",
    "noscript",
    "iframe",
    "frame",
    "frameset",
    "object",
    "embed",
    "applet",
    "math",
    "template",
    "portal",
    "style",
    "link",
    "base",
    "basefont",
    "meta",
    "title",
    "input",
    "button",
    "select",
    "textarea",
    "option",
    "optgroup",
    "datalist",
    "audio",
    "video",
    "canvas",
    "xml",
    "xmp",
    "noembed",
    "noframes",
    "plaintext",
    "listing",
    "bgsound",
    "keygen",
    "foreignobject",
    "set",
];

const HTML_VOID_ELEMENTS: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// The attributes of `<html>` and `<body>` that change how a message looks.
const PAGE_ATTRIBUTES: [&str; 11] = [
    "style",
    "class",
    "id",
    "dir",
    "lang",
    "bgcolor",
    "text",
    "link",
    "vlink",
    "alink",
    "background",
];
const COLOR_ATTRIBUTES: [&str; 5] = ["bgcolor", "color", "text", "link", "background"];
const COLOR_PROPERTIES: [&str; 4] = [
    "color",
    "background",
    "background-color",
    "background-image",
];
/// Values that leave the color of the page as it is.
const NEUTRAL_COLORS: [&str; 7] = [
    "inherit",
    "initial",
    "unset",
    "revert",
    "currentcolor",
    "transparent",
    "none",
];

/// A message as its sender designed it, without anything that could run, submit, or track. Unlike
/// [`super::EmailAst::sanitized_html`] it keeps style sheets, colors, and layout, so only a view
/// that blocks scripts and network access may show it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OriginalHtml {
    pub title: Option<String>,
    /// The style sheets of the message, in order.
    pub css: String,
    /// The attributes for `<html>` and `<body>`, ready to follow the tag name.
    pub html_attributes: String,
    pub body_attributes: String,
    pub body: String,
    /// Whether the sender chose a text color or a background anywhere.
    pub styles_colors: bool,
}

impl OriginalHtml {
    pub fn read(raw_html: &str) -> Self {
        let dom = ArenaDom::parse_with_scripting(raw_html, false);
        let use_index = SvgUseIndex::build(&dom);
        let mut sanitizer = DomSanitizer {
            dom: &dom,
            use_index: &use_index,
            allow_svg: true,
            strip_trackers: true,
            collect_metadata: true,
            page: Self::default(),
            dark_color_scheme_meta: false,
            kept_use_count: 0,
        };
        sanitizer.walk_document();

        let mut page = sanitizer.page;
        page.css = neutralize_css_tag_breakout(&page.css);
        if sanitizer.dark_color_scheme_meta {
            page.css.insert_str(0, DARK_COLOR_SCHEME_CSS);
        }
        page.styles_colors |= declares_colors(&page.css);
        page.title = page
            .title
            .map(|title| title.trim().to_string())
            .filter(|title| !title.is_empty());

        if !is_clean_html5_body(&page.body, true) || page.css.contains("</") {
            page.body = sanitize_email_html(&page.body).html;
            page.css = neutralize_css_tag_breakout(&page.css);
        }
        page
    }
}

/// Sanitizes an HTML fragment (such as a reusable HTML signature) while preserving safe inline
/// formatting, tables, links, colors, and images. Strips scripts, event handlers, active URIs,
/// and outer document wrappers.
pub fn sanitize_html_fragment(raw_html: &str) -> String {
    let dom = ArenaDom::parse_with_scripting(raw_html, false);
    let use_index = SvgUseIndex::build(&dom);
    let mut sanitizer = DomSanitizer {
        dom: &dom,
        use_index: &use_index,
        allow_svg: false,
        strip_trackers: false,
        collect_metadata: false,
        page: OriginalHtml::default(),
        dark_color_scheme_meta: false,
        kept_use_count: 0,
    };
    sanitizer.walk_document();

    let body = sanitizer.page.body;
    if is_clean_html5_body(&body, false) {
        body.trim().to_string()
    } else {
        sanitize_email_html(raw_html).html.trim().to_string()
    }
}

struct SvgUseIndex {
    id_to_nodes: HashMap<String, Vec<usize>>,
    contains_use: Vec<bool>,
}

impl SvgUseIndex {
    fn build(dom: &ArenaDom) -> Self {
        let has_svg_use = dom.nodes.iter().any(|node| {
            matches!(
                &node.kind,
                DomNodeKind::Element(el)
                    if &*el.name.ns == SVG_NAMESPACE
                        && str::eq_ignore_ascii_case(&el.name.local, "use")
            )
        });
        if !has_svg_use {
            return Self {
                id_to_nodes: HashMap::new(),
                contains_use: Vec::new(),
            };
        }

        let mut id_to_nodes: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, node) in dom.nodes.iter().enumerate() {
            if let DomNodeKind::Element(el) = &node.kind
                && let Some(id) = attr_value(&el.attrs, "id")
                && !id.is_empty()
            {
                id_to_nodes.entry(id.to_string()).or_default().push(idx);
            }
        }

        let mut contains_use = vec![false; dom.nodes.len()];
        let mut visit_state = vec![0u8; dom.nodes.len()];
        let mut stack = Vec::new();
        for start in 0..dom.nodes.len() {
            if visit_state[start] != 0 {
                continue;
            }
            stack.push(start);
            while let Some(id) = stack.pop() {
                if visit_state[id] == 2 {
                    continue;
                }
                if visit_state[id] == 0 {
                    visit_state[id] = 1;
                    stack.push(id);
                    for &child in &dom.node(id).children {
                        if visit_state[child] == 0 {
                            stack.push(child);
                        }
                    }
                } else {
                    let mut has_use = match &dom.node(id).kind {
                        DomNodeKind::Element(el) => {
                            &*el.name.ns == SVG_NAMESPACE
                                && str::eq_ignore_ascii_case(&el.name.local, "use")
                        }
                        _ => false,
                    };
                    for &child in &dom.node(id).children {
                        if contains_use[child] {
                            has_use = true;
                            break;
                        }
                    }
                    contains_use[id] = has_use;
                    visit_state[id] = 2;
                }
            }
        }

        Self {
            id_to_nodes,
            contains_use,
        }
    }

    fn targets_are_safe(
        &self,
        dom: &ArenaDom,
        use_node: usize,
        attrs: &[(String, String)],
    ) -> bool {
        let mut saw_local_target = false;
        for (name, value) in attrs {
            if !name.eq_ignore_ascii_case("href") && !name.eq_ignore_ascii_case("xlink:href") {
                continue;
            }
            if !is_local_svg_fragment(value) {
                continue;
            }
            saw_local_target = true;
            let Some(target_id) = value.trim().strip_prefix('#') else {
                return false;
            };
            let Some(target_nodes) = self.id_to_nodes.get(target_id) else {
                return false;
            };
            for &target in target_nodes {
                if self.contains_use[target] || is_ancestor(dom, target, use_node) {
                    return false;
                }
            }
        }
        saw_local_target
    }
}

fn is_ancestor(dom: &ArenaDom, candidate: usize, mut node: usize) -> bool {
    let mut steps = 0;
    while steps <= dom.nodes.len() {
        if node == candidate {
            return true;
        }
        let Some(parent) = dom.node(node).parent else {
            return false;
        };
        node = parent;
        steps += 1;
    }
    true
}

#[derive(Clone, Copy)]
struct WalkScope {
    emit_body: bool,
    in_svg: bool,
    in_svg_definition: bool,
    in_svg_text: bool,
}

struct DomSanitizer<'a> {
    dom: &'a ArenaDom,
    use_index: &'a SvgUseIndex,
    allow_svg: bool,
    strip_trackers: bool,
    collect_metadata: bool,
    page: OriginalHtml,
    dark_color_scheme_meta: bool,
    kept_use_count: usize,
}

enum WalkStep<'a> {
    Node { id: usize, scope: WalkScope },
    CloseTag(&'a str),
}

impl<'a> DomSanitizer<'a> {
    fn walk_document(&mut self) {
        let root_scope = WalkScope {
            emit_body: false,
            in_svg: false,
            in_svg_definition: false,
            in_svg_text: false,
        };
        let mut stack = Vec::new();
        self.push_children(&mut stack, 0, root_scope);

        while let Some(step) = stack.pop() {
            match step {
                WalkStep::CloseTag(tag) => {
                    self.page.body.push_str("</");
                    self.page.body.push_str(tag);
                    self.page.body.push('>');
                }
                WalkStep::Node { id, scope } => match &self.dom.node(id).kind {
                    DomNodeKind::Document => self.push_children(&mut stack, id, scope),
                    DomNodeKind::Comment => {}
                    DomNodeKind::Text(text) => {
                        if !scope.emit_body || (scope.in_svg && !scope.in_svg_text) {
                            continue;
                        }
                        push_escaped_text(&mut self.page.body, text);
                    }
                    DomNodeKind::Element(el) => {
                        let ns: &str = &el.name.ns;
                        if ns == HTML_NAMESPACE {
                            self.visit_html_element(
                                &mut stack,
                                id,
                                &el.name.local,
                                &el.attrs,
                                scope,
                            );
                        } else if ns == SVG_NAMESPACE {
                            self.visit_svg_element(
                                &mut stack,
                                id,
                                &el.name.local,
                                &el.attrs,
                                scope,
                            );
                        }
                    }
                },
            }
        }
    }

    fn push_children(&self, stack: &mut Vec<WalkStep<'a>>, parent: usize, scope: WalkScope) {
        for &child in self.dom.node(parent).children.iter().rev() {
            stack.push(WalkStep::Node { id: child, scope });
        }
    }

    fn visit_html_element(
        &mut self,
        stack: &mut Vec<WalkStep<'a>>,
        id: usize,
        tag: &'a str,
        attrs: &[(String, String)],
        scope: WalkScope,
    ) {
        if scope.in_svg {
            return;
        }

        match tag {
            "html" => {
                if self.collect_metadata {
                    self.page.styles_colors |= chooses_colors(attrs);
                    self.page.html_attributes = page_attributes(attrs);
                }
                self.push_children(stack, id, scope);
                return;
            }
            "head" => {
                self.push_children(
                    stack,
                    id,
                    WalkScope {
                        emit_body: false,
                        ..scope
                    },
                );
                return;
            }
            "body" => {
                if self.collect_metadata {
                    self.page.styles_colors |= chooses_colors(attrs);
                    self.page.body_attributes = page_attributes(attrs);
                }
                self.push_children(
                    stack,
                    id,
                    WalkScope {
                        emit_body: true,
                        ..scope
                    },
                );
                return;
            }
            "title" => {
                if self.collect_metadata {
                    let mut text = String::new();
                    collect_direct_text(self.dom, id, &mut text);
                    self.page.title.get_or_insert_default().push_str(&text);
                }
                return;
            }
            "style" => {
                if self.collect_metadata && self.page.css.len() < MAX_INLINE_STYLE_CSS_BYTES {
                    let before = self.page.css.len();
                    collect_direct_text_bounded(
                        self.dom,
                        id,
                        &mut self.page.css,
                        MAX_INLINE_STYLE_CSS_BYTES,
                    );
                    if self.page.css.len() > before
                        && self.page.css.len() < MAX_INLINE_STYLE_CSS_BYTES
                    {
                        self.page.css.push('\n');
                    }
                }
                return;
            }
            "meta" => {
                if self.collect_metadata && meta_declares_dark_color_scheme(attrs) {
                    self.dark_color_scheme_meta = true;
                }
                return;
            }
            "form" => {
                if scope.emit_body {
                    self.push_children(stack, id, scope);
                }
                return;
            }
            _ if is_stripped_html_element(tag) => return,
            _ => {}
        }

        if !scope.emit_body {
            return;
        }

        let normalized_tag = if tag == "image" { "img" } else { tag };
        if !is_valid_tag_name(normalized_tag) {
            return;
        }

        if normalized_tag == "img" && self.strip_trackers && is_tracking_image(attrs) {
            return;
        }

        let sanitized_attrs = sanitize_html_attributes(normalized_tag, attrs);
        if self.collect_metadata {
            self.page.styles_colors |= chooses_colors(&sanitized_attrs);
        }

        self.page.body.push('<');
        self.page.body.push_str(normalized_tag);
        write_attributes(&mut self.page.body, &sanitized_attrs);
        self.page.body.push('>');

        if HTML_VOID_ELEMENTS.contains(&normalized_tag) {
            return;
        }

        stack.push(WalkStep::CloseTag(normalized_tag));
        self.push_children(stack, id, scope);
    }

    fn visit_svg_element(
        &mut self,
        stack: &mut Vec<WalkStep<'a>>,
        id: usize,
        tag_local: &'a str,
        attrs: &[(String, String)],
        scope: WalkScope,
    ) {
        if !self.allow_svg || !scope.emit_body || !is_valid_tag_name(tag_local) {
            return;
        }

        let tag_lower = tag_local.to_ascii_lowercase();
        if scope.in_svg {
            if !ALLOWED_SVG_CHILD_ELEMENTS.contains(&tag_lower.as_str()) {
                return;
            }
        } else if tag_lower != "svg" {
            return;
        }

        if tag_lower == "use"
            && (scope.in_svg_definition
                || self.kept_use_count >= MAX_SVG_USE_ELEMENTS
                || !self.use_index.targets_are_safe(self.dom, id, attrs))
        {
            return;
        }

        let Some(sanitized_attrs) = sanitize_svg_attributes(&tag_lower, attrs) else {
            return;
        };

        if tag_lower == "use" {
            self.kept_use_count += 1;
        }
        if self.collect_metadata {
            self.page.styles_colors |= chooses_colors(&sanitized_attrs);
        }

        let is_empty_child =
            tag_lower == "use" || (tag_lower != "svg" && self.dom.node(id).children.is_empty());
        self.page.body.push('<');
        self.page.body.push_str(tag_local);
        write_attributes(&mut self.page.body, &sanitized_attrs);

        if is_empty_child {
            self.page.body.push_str("/>");
            return;
        }

        self.page.body.push('>');
        let child_scope = WalkScope {
            emit_body: true,
            in_svg: true,
            in_svg_definition: scope.in_svg_definition
                || SVG_DEFINITION_CONTAINERS.contains(&tag_lower.as_str()),
            in_svg_text: scope.in_svg_text || matches!(tag_lower.as_str(), "text" | "tspan"),
        };
        stack.push(WalkStep::CloseTag(tag_local));
        self.push_children(stack, id, child_scope);
    }
}

fn is_clean_html5_body(body_html: &str, allow_svg: bool) -> bool {
    let modes: &[bool] = if body_html
        .as_bytes()
        .windows(8)
        .any(|w| w.eq_ignore_ascii_case(b"noscript"))
    {
        &[false, true]
    } else {
        &[false]
    };
    for &scripting_enabled in modes {
        let dom = ArenaDom::parse_with_scripting_uncapped(body_html, scripting_enabled);
        if dom.truncated || !verify_dom_invariants(&dom, allow_svg) {
            return false;
        }
    }
    true
}

fn verify_dom_invariants(dom: &ArenaDom, allow_svg: bool) -> bool {
    let use_index = SvgUseIndex::build(dom);
    let mut use_count = 0usize;

    for &html_id in &dom.node(0).children {
        let DomNodeKind::Element(html_el) = &dom.node(html_id).kind else {
            return false;
        };
        if &*html_el.name.ns != HTML_NAMESPACE
            || &*html_el.name.local != "html"
            || !html_el.attrs.is_empty()
        {
            return false;
        }
        for &section_id in &dom.node(html_id).children {
            let DomNodeKind::Element(section_el) = &dom.node(section_id).kind else {
                return false;
            };
            if &*section_el.name.ns != HTML_NAMESPACE || !section_el.attrs.is_empty() {
                return false;
            }
            match &*section_el.name.local {
                "head" => {
                    if !dom.node(section_id).children.is_empty() {
                        return false;
                    }
                }
                "body" => {
                    for &child in &dom.node(section_id).children {
                        if !verify_subtree(
                            dom,
                            child,
                            &use_index,
                            allow_svg,
                            false,
                            false,
                            &mut use_count,
                        ) {
                            return false;
                        }
                    }
                }
                _ => return false,
            }
        }
    }
    true
}

fn verify_subtree(
    dom: &ArenaDom,
    root: usize,
    use_index: &SvgUseIndex,
    allow_svg: bool,
    root_in_svg: bool,
    root_in_svg_definition: bool,
    use_count: &mut usize,
) -> bool {
    let mut stack = vec![(root, root_in_svg, root_in_svg_definition)];
    while let Some((id, in_svg, in_svg_definition)) = stack.pop() {
        let node = dom.node(id);
        if node.template_contents.is_some() {
            return false;
        }

        match &node.kind {
            DomNodeKind::Text(_) => {}
            DomNodeKind::Comment | DomNodeKind::Document => return false,
            DomNodeKind::Element(el) => {
                let ns: &str = &el.name.ns;
                let local: &str = &el.name.local;
                if ns == HTML_NAMESPACE {
                    if in_svg
                        || matches!(local, "html" | "head" | "body" | "form")
                        || is_stripped_html_element(local)
                        || !html_attrs_are_clean(local, &el.attrs)
                    {
                        return false;
                    }
                    for &child in node.children.iter().rev() {
                        stack.push((child, false, false));
                    }
                } else if ns == SVG_NAMESPACE {
                    if !allow_svg {
                        return false;
                    }
                    let lower = local.to_ascii_lowercase();
                    if in_svg {
                        if !ALLOWED_SVG_CHILD_ELEMENTS.contains(&lower.as_str()) {
                            return false;
                        }
                    } else if lower != "svg" {
                        return false;
                    }
                    if !svg_attrs_are_clean(&lower, &el.attrs) {
                        return false;
                    }
                    if lower == "use" {
                        if in_svg_definition
                            || *use_count >= MAX_SVG_USE_ELEMENTS
                            || !use_index.targets_are_safe(dom, id, &el.attrs)
                        {
                            return false;
                        }
                        *use_count += 1;
                    }
                    let next_def =
                        in_svg_definition || SVG_DEFINITION_CONTAINERS.contains(&lower.as_str());
                    for &child in node.children.iter().rev() {
                        stack.push((child, true, next_def));
                    }
                } else {
                    return false;
                }
            }
        }
    }
    true
}

fn html_attrs_are_clean(tag: &str, attrs: &[(String, String)]) -> bool {
    let allows_srcset = matches!(tag, "img" | "source");
    for (name, value) in attrs {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on")
            || matches!(
                lower.as_str(),
                "ping" | "autofocus" | "formaction" | "srcdoc" | "dynsrc" | "lowsrc"
            )
        {
            return false;
        }
        if lower == "srcset" {
            if !allows_srcset {
                return false;
            }
            if sanitize_srcset(value).as_deref() != Some(value.as_str()) {
                return false;
            }
        }
        if is_url_attribute(&lower) && is_active_url(value) {
            return false;
        }
    }
    true
}

fn svg_attrs_are_clean(tag_lower: &str, attrs: &[(String, String)]) -> bool {
    let mut has_local_href = false;
    for (name, value) in attrs {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on")
            || matches!(
                lower.as_str(),
                "ping" | "autofocus" | "formaction" | "srcdoc"
            )
        {
            return false;
        }
        if matches!(lower.as_str(), "href" | "xlink:href") {
            if !is_local_svg_fragment(value) {
                return false;
            }
            has_local_href = true;
        }
        if is_svg_paint_or_style_attr(&lower) && has_non_local_url_reference(value) {
            return false;
        }
        if is_url_attribute(&lower) && is_active_url(value) {
            return false;
        }
    }
    !(tag_lower == "use" && !has_local_href)
}

fn is_stripped_html_element(tag: &str) -> bool {
    tag.starts_with("animate") || STRIPPED_HTML_ELEMENTS.contains(&tag)
}

fn is_valid_tag_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

fn is_valid_attr_name(name: &str) -> bool {
    !name.is_empty()
        && !name.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'"' | b'\'' | b'>' | b'<' | b'/' | b'=')
        })
}

fn is_url_attribute(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "href"
            | "src"
            | "action"
            | "xlink:href"
            | "background"
            | "poster"
            | "cite"
            | "data"
            | "codebase"
            | "longdesc"
    )
}

fn is_svg_paint_or_style_attr(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "fill"
            | "stroke"
            | "clip-path"
            | "mask"
            | "filter"
            | "marker-start"
            | "marker-mid"
            | "marker-end"
            | "style"
    )
}

fn collect_direct_text(dom: &ArenaDom, id: usize, out: &mut String) {
    for &child in &dom.node(id).children {
        if let DomNodeKind::Text(text) = &dom.node(child).kind {
            out.push_str(text);
        }
    }
}

fn collect_direct_text_bounded(dom: &ArenaDom, id: usize, out: &mut String, max_bytes: usize) {
    for &child in &dom.node(id).children {
        if out.len() >= max_bytes {
            break;
        }
        if let DomNodeKind::Text(text) = &dom.node(child).kind {
            let remaining = max_bytes - out.len();
            if text.len() <= remaining {
                out.push_str(text);
            } else {
                let end = text.floor_char_boundary(remaining);
                out.push_str(&text[..end]);
                break;
            }
        }
    }
}

fn neutralize_css_tag_breakout(css: &str) -> String {
    // Prevent any raw-text `</style>` or `</script>` breakout when interpolated into `<style>`.
    css.replace("</", "<\\/")
}

fn push_escaped_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_escaped_attr_value(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn write_attributes(out: &mut String, attrs: &[(String, String)]) {
    for (name, value) in attrs {
        out.push(' ');
        out.push_str(name);
        out.push_str("=\"");
        push_escaped_attr_value(out, value);
        out.push('"');
    }
}

fn attr_value<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn page_attributes(attrs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, value) in attrs {
        let lower = name.to_ascii_lowercase();
        if !PAGE_ATTRIBUTES.contains(&lower.as_str()) {
            continue;
        }
        if lower == "background" && is_active_url(value) {
            continue;
        }
        out.push(' ');
        out.push_str(&lower);
        out.push_str("=\"");
        push_escaped_attr_value(&mut out, value);
        out.push('"');
    }
    out
}

fn meta_declares_dark_color_scheme(attrs: &[(String, String)]) -> bool {
    let Some(name) = attr_value(attrs, "name") else {
        return false;
    };
    let name = name.trim();
    let is_color_scheme = name.eq_ignore_ascii_case("color-scheme")
        || name.eq_ignore_ascii_case("supported-color-schemes")
        || name.eq_ignore_ascii_case("color-schemes")
        || name.eq_ignore_ascii_case("supported-color-scheme");
    if !is_color_scheme {
        return false;
    }
    attr_value(attrs, "content").is_some_and(|content| {
        content
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("dark"))
    })
}

fn sanitize_html_attributes(tag: &str, attrs: &[(String, String)]) -> Vec<(String, String)> {
    let allows_srcset = matches!(tag, "img" | "source");
    let mut kept = Vec::with_capacity(attrs.len());

    for (name, value) in attrs {
        if !is_valid_attr_name(name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on")
            || matches!(
                lower.as_str(),
                "ping" | "autofocus" | "formaction" | "srcdoc" | "dynsrc" | "lowsrc"
            )
        {
            continue;
        }
        if lower == "srcset" {
            if allows_srcset && let Some(clean) = sanitize_srcset(value) {
                kept.push((name.clone(), clean));
            }
            continue;
        }
        if is_url_attribute(&lower) && is_active_url(value) {
            continue;
        }
        kept.push((name.clone(), value.clone()));
    }
    kept
}

fn sanitize_svg_attributes(
    tag_lower: &str,
    attrs: &[(String, String)],
) -> Option<Vec<(String, String)>> {
    let mut has_local_href = false;
    let mut has_non_local_href = false;
    let mut kept = Vec::with_capacity(attrs.len());

    for (name, value) in attrs {
        if !is_valid_attr_name(name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("on")
            || matches!(
                lower.as_str(),
                "ping" | "autofocus" | "formaction" | "srcdoc"
            )
        {
            continue;
        }
        if matches!(lower.as_str(), "href" | "xlink:href") {
            if is_local_svg_fragment(value) {
                has_local_href = true;
                kept.push((name.clone(), value.clone()));
            } else {
                has_non_local_href = true;
            }
            continue;
        }
        if is_svg_paint_or_style_attr(&lower) && has_non_local_url_reference(value) {
            continue;
        }
        if is_url_attribute(&lower) && is_active_url(value) {
            continue;
        }
        kept.push((name.clone(), value.clone()));
    }

    if (tag_lower == "feimage" && has_non_local_href) || (tag_lower == "use" && !has_local_href) {
        return None;
    }

    Some(kept)
}

fn is_local_svg_fragment(value: &str) -> bool {
    let trimmed = value.trim();
    let Some(id) = trimmed.strip_prefix('#') else {
        return false;
    };
    !id.is_empty()
        && !id.chars().any(|c| {
            c.is_ascii_control()
                || c.is_ascii_whitespace()
                || matches!(c, '%' | '\\' | '#' | '?' | '/' | '"' | '\'' | '(' | ')')
        })
}

fn has_non_local_url_reference(value: &str) -> bool {
    if value.contains('\\') {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("url(") {
        let after = &rest[pos + 4..];
        let Some(close_pos) = after.find(')') else {
            return true;
        };
        let inside = after[..close_pos].trim();
        let unquoted = if let Some(s) = inside.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
        {
            s
        } else if let Some(s) = inside.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            s
        } else {
            inside
        };
        if !is_local_svg_fragment(unquoted) {
            return true;
        }
        rest = &after[close_pos + 1..];
    }
    false
}

fn is_tracking_image(attrs: &[(String, String)]) -> bool {
    is_tracking_pixel(
        attr_value(attrs, "src").unwrap_or_default(),
        attr_value(attrs, "width"),
        attr_value(attrs, "height"),
        attr_value(attrs, "style"),
    )
}

fn is_active_url(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect::<String>()
        .trim_start()
        .to_ascii_lowercase();
    normalized.starts_with("javascript:")
        || normalized.starts_with("vbscript:")
        || normalized.starts_with("data:text/html")
}

fn sanitize_srcset(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    let mut rest = raw;

    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }

        let url_end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let raw_url = &rest[..url_end];
        rest = &rest[url_end..];

        let (url, descriptor) = if raw_url.ends_with(',') {
            (raw_url.trim_end_matches(','), "")
        } else {
            rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let mut in_parens = false;
            let mut desc_end = rest.len();
            for (i, ch) in rest.char_indices() {
                match ch {
                    '(' => in_parens = true,
                    ')' => in_parens = false,
                    ',' if !in_parens => {
                        desc_end = i;
                        break;
                    }
                    _ => {}
                }
            }
            let desc = rest[..desc_end].trim_end_matches(|c: char| c.is_ascii_whitespace());
            rest = rest.get(desc_end..).unwrap_or("");
            if let Some(after_comma) = rest.strip_prefix(',') {
                rest = after_comma;
            }
            (raw_url, desc)
        };

        if url.is_empty() || is_active_url(url) {
            continue;
        }
        if descriptor.is_empty() {
            kept.push(url.to_string());
        } else {
            kept.push(format!("{url} {descriptor}"));
        }
    }

    if kept.is_empty() {
        None
    } else {
        Some(kept.join(", "))
    }
}

fn chooses_colors(attrs: &[(String, String)]) -> bool {
    let is_chosen = |value: &str| {
        let value = value.trim().to_ascii_lowercase();
        !value.is_empty() && !NEUTRAL_COLORS.contains(&value.as_str())
    };
    COLOR_ATTRIBUTES
        .iter()
        .any(|name| attr_value(attrs, name).is_some_and(is_chosen))
        || attr_value(attrs, "style").is_some_and(declares_colors)
}

fn declares_colors(css: &str) -> bool {
    css.split(['{', '}', ';']).any(|declaration| {
        let Some((property, value)) = declaration.split_once(':') else {
            return false;
        };
        let property = property.trim().to_ascii_lowercase();
        let value = value.trim().to_ascii_lowercase();
        let value = value.trim_end_matches("!important").trim_end();
        COLOR_PROPERTIES.contains(&property.as_str())
            && !value.is_empty()
            && !NEUTRAL_COLORS.contains(&value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_html5_element_names(html: &str) -> Vec<String> {
        let dom = ArenaDom::parse_with_scripting(html, false);
        let mut names = Vec::new();
        for node in &dom.nodes {
            if let DomNodeKind::Element(el) = &node.kind {
                names.push(str::to_ascii_lowercase(&el.name.local));
            }
        }
        names
    }

    #[test]
    fn the_design_of_a_message_survives_and_everything_active_goes() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html dir="ltr"><head><title> News </title>
            <meta http-equiv="refresh" content="0;url=https://evil.example">
            <link rel="stylesheet" href="https://evil.example/a.css"><base href="https://evil.example">
            <style>body{font-family:serif} .lead{color:#333}</style></head>
            <body bgcolor="#f6f6f6" onload="run()" style="margin:0">
            <p class="lead" onclick="run()">Hello</p>
            <a href="javascript:run()">x</a>
            <form action="https://evil.example"><b>Kept</b><input name="q"></form>
            <img src="https://cdn.example/a.png" srcset="https://cdn.example/a2.png 2x">
            <img src="https://cdn.example/open.gif" width="1" height="1">
            <script>run()</script></body></html>"##,
        );

        assert_eq!(page.title.as_deref(), Some("News"));
        assert!(page.css.contains(".lead{color:#333}"));
        assert_eq!(page.html_attributes, " dir=\"ltr\"");
        assert_eq!(
            page.body_attributes,
            " bgcolor=\"#f6f6f6\" style=\"margin:0\""
        );
        assert!(page.body.contains("<p class=\"lead\">Hello</p>"));
        assert!(page.body.contains("<b>Kept</b>"));
        assert!(page.body.contains(
            "<img src=\"https://cdn.example/a.png\" srcset=\"https://cdn.example/a2.png 2x\">"
        ));
        for gone in ["script", "run()", "evil.example", "open.gif"] {
            assert!(!page.body.contains(gone), "{gone} is still there");
        }
    }

    #[test]
    fn color_scheme_meta_preserves_dark_mode_declaration_in_css() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html><head>
            <meta name="color-scheme" content="light dark">
            <meta name="supported-color-schemes" content="light dark">
            <style>.copy { font-size: 15px; }</style>
            </head><body><p class="copy">Hello</p></body></html>"##,
        );

        assert!(!page.body.contains("<meta"));
        assert!(
            page.css
                .starts_with(":root { color-scheme: light dark; }\n")
        );
        assert_eq!(
            page.css.matches("color-scheme: light dark").count(),
            1,
            "duplicate color-scheme meta tags should emit only one root declaration"
        );
        assert!(page.css.contains(".copy { font-size: 15px; }"));
        assert!(!page.styles_colors);

        let supported_only = OriginalHtml::read(
            r##"<html><head><meta name="supported-color-schemes" content="dark light"></head><body><p>Hi</p></body></html>"##,
        );
        assert!(supported_only.css.contains("color-scheme: light dark"));

        let light_only = OriginalHtml::read(
            r##"<html><head><meta name="color-scheme" content="light"></head><body><p>Hi</p></body></html>"##,
        );
        assert!(!light_only.css.contains("color-scheme"));
    }

    #[test]
    fn safe_inline_svg_survives_while_active_and_external_svg_features_are_stripped() {
        let page = OriginalHtml::read(
            r##"<html><head><title>Invoice</title></head><body>
            <svg width="24" height="24" viewBox="0 0 24 24" onload="run()" onclick="run()">
                <title>Brand Mark</title>
                <defs>
                    <linearGradient id="brand-grad"><stop offset="0%" stop-color="#111"/><stop offset="100%" stop-color="#555"/></linearGradient>
                    <clipPath id="clip-box"><rect width="24" height="24" rx="4"/></clipPath>
                    <symbol id="check"><path d="M4 12l4 4 12-12"/></symbol>
                    <linearGradient id="ext-grad" xlink:href="https://evil.test/g.svg#g"></linearGradient>
                    <filter id="ext-filter"><feImage xlink:href="https://evil.test/leak.png"/></filter>
                </defs>
                <g clip-path="url(#clip-box)">
                    <path fill="url(#brand-grad)" d="M0 0h24v24H0z" onmouseover="run()"/>
                    <circle cx="12" cy="12" r="8"/>
                    <text x="2" y="20"><tspan>OK</tspan></text>
                    <use href="#check"/>
                    <use xlink:href="#check"/>
                    <use xlink:href="https://evil.test/x#icon"/>
                    <use href="javascript:run()"/>
                    <path fill="url(https://evil.test/p.svg#p)" d="M1 1h2v2H1z"/>
                </g>
                <script>alert(1)</script>
                <foreignObject width="100" height="100"><div>injected-foreign</div></foreignObject>
                <animate attributeName="href" to="javascript:run()"/>
                <animateTransform attributeName="transform" type="rotate"/>
                <set attributeName="onmouseover" to="run()"/>
            </svg>
            </body></html>"##,
        );

        assert_eq!(page.title.as_deref(), Some("Invoice"));
        for kept in [
            "<svg width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">",
            "<linearGradient id=\"brand-grad\">",
            "<clipPath id=\"clip-box\">",
            "<symbol id=\"check\">",
            "clip-path=\"url(#clip-box)\"",
            "fill=\"url(#brand-grad)\"",
            "<circle cx=\"12\" cy=\"12\" r=\"8\"/>",
            "<text x=\"2\" y=\"20\"><tspan>OK</tspan></text>",
            "<use href=\"#check\"/>",
            "<use xlink:href=\"#check\"/>",
        ] {
            assert!(
                page.body.contains(kept),
                "expected {kept:?} in sanitized body:\n{}",
                page.body
            );
        }
        for gone in [
            "onload",
            "onclick",
            "onmouseover",
            "run()",
            "<script",
            "alert(1)",
            "foreignObject",
            "injected-foreign",
            "<animate",
            "<set",
            "feImage",
            "evil.test",
            "Brand Mark",
        ] {
            assert!(
                !page.body.contains(gone),
                "expected {gone:?} to be stripped from body:\n{}",
                page.body
            );
        }
    }

    #[test]
    fn srcset_preserves_retina_and_comma_urls_while_stripping_unsafe_schemes() {
        let page = OriginalHtml::read(
            r##"<img src="https://cdn.example/logo.png" srcset="https://cdn.example/w_400,c_limit,f_auto/logo.png 1x, https://cdn.example/w_800,c_limit,f_auto/logo.png 2x">
            <img src="https://cdn.example/mix.png" srcset="javascript:alert(1) 1x, vbscript:bad 2x, data:text/html,<script>x</script> 3x, https://cdn.example/safe@2x.png 2x">
            <img src="https://cdn.example/bad.png" srcset="javascript:alert(1) 1x, data:text/html;base64,PHNjcmlwdD4= 2x">"##,
        );

        assert!(page.body.contains(
            "srcset=\"https://cdn.example/w_400,c_limit,f_auto/logo.png 1x, https://cdn.example/w_800,c_limit,f_auto/logo.png 2x\""
        ));
        assert!(
            page.body
                .contains("srcset=\"https://cdn.example/safe@2x.png 2x\"")
        );
        assert!(
            page.body
                .contains("<img src=\"https://cdn.example/bad.png\">")
        );
        for gone in ["javascript:", "vbscript:", "data:text/html"] {
            assert!(!page.body.contains(gone), "{gone} leaked into body");
        }
    }

    #[test]
    fn body_style_blocks_and_table_layout_attributes_survive() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html><head>
            <link rel="stylesheet" href="https://evil.test/s.css">
            <style>.head-rule { color: #111; }</style>
            </head>
            <body bgcolor="#fafafa" background="javascript:run()">
            <style>@media (max-width: 600px) { .wrap { width: 100% !important; } }</style>
            <center>
                <table class="wrap" width="600" cellpadding="12" cellspacing="0" border="0" align="center" bgcolor="#ffffff">
                    <tr>
                        <td valign="top" width="300" height="40" background="cid:bg@acme" style="padding:16px">
                            <font face="Georgia" size="3" color="#222222">Left</font>
                        </td>
                        <td valign="middle" background="javascript:run()">Right</td>
                    </tr>
                </table>
            </center>
            </body></html>"##,
        );

        assert!(page.css.contains(".head-rule { color: #111; }"));
        assert!(
            page.css
                .contains("@media (max-width: 600px) { .wrap { width: 100% !important; } }")
        );
        assert_eq!(page.body_attributes, " bgcolor=\"#fafafa\"");
        for kept in [
            "<center>",
            "width=\"600\"",
            "cellpadding=\"12\"",
            "cellspacing=\"0\"",
            "border=\"0\"",
            "align=\"center\"",
            "bgcolor=\"#ffffff\"",
            "valign=\"top\"",
            "height=\"40\"",
            "background=\"cid:bg@acme\"",
            "style=\"padding:16px\"",
            "<font face=\"Georgia\" size=\"3\" color=\"#222222\">Left</font>",
        ] {
            assert!(
                page.body.contains(kept),
                "expected {kept:?} in body:\n{}",
                page.body
            );
        }
        for gone in ["evil.test", "javascript:", "<style", "<link"] {
            assert!(!page.body.contains(gone), "{gone} leaked into body");
        }
    }

    #[test]
    fn any_chosen_text_color_or_background_counts_and_neutral_values_do_not() {
        for colored in [
            r##"<p style="color:#222">x</p>"##,
            r##"<p style="font-size:12px; BACKGROUND-COLOR: white">x</p>"##,
            r##"<font color="navy">x</font>"##,
            r##"<table bgcolor="#ffffff"><tr><td>x</td></tr></table>"##,
            r##"<body text="black">x</body>"##,
            r##"<style>@media (min-width:1px){ td { background:#fff } }</style><p>x</p>"##,
        ] {
            assert!(OriginalHtml::read(colored).styles_colors, "{colored}");
        }
        for plain in [
            "<p>x</p>",
            r##"<p style="border-color:red;font-weight:bold">x</p>"##,
            r##"<p style="color:inherit;background:transparent !important">x</p>"##,
            "<style>p { margin: 0 }</style><p>x</p>",
        ] {
            assert!(!OriginalHtml::read(plain).styles_colors, "{plain}");
        }
    }

    #[test]
    fn foreign_content_mxss_and_css_breakout_payloads_produce_zero_forbidden_elements() {
        let payloads = [
            (
                "foreign_svg_style_cdata_breakout",
                r#"<svg><style><![CDATA[</style><link rel=preconnect href="https://tracker.example">]]></style></svg>"#,
            ),
            (
                "self_closing_svg_cdata",
                r#"<svg/><![CDATA[ > <link rel=preconnect href="https://tracker.example"> ]]>"#,
            ),
            (
                "self_closing_math_cdata",
                r#"<math/><![CDATA[ > <link rel=preconnect href="https://tracker.example"> ]]>"#,
            ),
            (
                "svg_closed_by_html_end_tag_cdata",
                r#"<div><svg><circle/></div><![CDATA[ > <link rel=preconnect href="https://tracker.example"> ]]>"#,
            ),
            (
                "nested_svg_xmp_namespace_drift",
                r#"<svg><svg><p></p><xmp><p><link rel=preconnect href="https://tracker.example"></xmp>"#,
            ),
            (
                "nested_svg_stripped",
                r#"<svg><svg><circle cx="1" cy="1" r="1"/></svg></svg>"#,
            ),
            (
                "mathml_mtext_integration_point",
                r#"<math><mtext><link rel=preconnect href="https://tracker.example"></mtext></math>"#,
            ),
            (
                "raw_text_noembed",
                r#"<noembed><link rel=preconnect href="https://tracker.example"></noembed>"#,
            ),
            (
                "raw_text_noframes",
                r#"<noframes><link rel=preconnect href="https://tracker.example"></noframes>"#,
            ),
            (
                "raw_text_plaintext",
                r#"<plaintext><link rel=preconnect href="https://tracker.example">"#,
            ),
            (
                "raw_text_listing",
                r#"<listing><link rel=preconnect href="https://tracker.example"></listing>"#,
            ),
            (
                "noscript_attribute_breakout",
                r#"<noscript><p title="</noscript><link rel=preconnect href=https://tracker.example>">"#,
            ),
            (
                "html_style_closing_sequence",
                r#"<style>/* </style */ body { content: "</script>"; }</style><p>Safe</p>"#,
            ),
            (
                "interactive_and_embedded_controls",
                r#"<button onclick="x()">Go</button><select><option>A</option></select><canvas></canvas><portal src="https://tracker.example"></portal><template><link rel=preconnect href="https://tracker.example"></template><bgsound src="https://tracker.example"><keygen>"#,
            ),
        ];

        let forbidden = [
            "link",
            "script",
            "style",
            "meta",
            "base",
            "form",
            "input",
            "button",
            "select",
            "textarea",
            "option",
            "object",
            "embed",
            "applet",
            "iframe",
            "frame",
            "frameset",
            "video",
            "audio",
            "canvas",
            "portal",
            "template",
            "noscript",
            "xmp",
            "noembed",
            "noframes",
            "plaintext",
            "listing",
            "math",
            "foreignobject",
            "animate",
            "set",
        ];

        for (case, payload) in payloads {
            let page = OriginalHtml::read(payload);
            assert!(
                !page.css.to_ascii_lowercase().contains("</style")
                    && !page.css.to_ascii_lowercase().contains("</script")
                    && !page.css.contains("</"),
                "[{case}] CSS breakout sequence survived: css={:?}",
                page.css
            );
            assert!(
                !page.css.contains("tracker.example"),
                "[{case}] foreign CSS payload leaked into page.css: {:?}",
                page.css
            );

            let full_doc = format!(
                "<!doctype html><html{}>
                <head><style>{}</style></head>
                <body{}>{}</body></html>",
                page.html_attributes, page.css, page.body_attributes, page.body
            );
            let parsed_body_tags = collect_html5_element_names(&page.body);
            for tag in forbidden {
                assert!(
                    !parsed_body_tags.iter().any(|t| t == tag),
                    "[{case}] forbidden <{tag}> survived HTML5 parse of body: {:?}",
                    page.body
                );
            }
            let full_dom = ArenaDom::parse_with_scripting(&full_doc, false);
            for node in &full_dom.nodes {
                if let DomNodeKind::Element(el) = &node.kind {
                    let local = str::to_ascii_lowercase(&el.name.local);
                    assert_ne!(
                        local, "link",
                        "[{case}] <link> escaped into rendered document: doc={full_doc:?}"
                    );
                    assert_ne!(
                        local, "script",
                        "[{case}] <script> escaped into rendered document: doc={full_doc:?}"
                    );
                }
            }
            assert!(
                is_clean_html5_body(&page.body, true),
                "[{case}] HTML5 invariant check failed: body={:?}",
                page.body
            );
            let fragment = sanitize_html_fragment(payload);
            let fragment_tags = collect_html5_element_names(&fragment);
            for tag in forbidden {
                assert!(
                    !fragment_tags.iter().any(|t| t == tag),
                    "[{case}] forbidden <{tag}> survived sanitize_html_fragment: {fragment:?}"
                );
            }
            assert!(
                is_clean_html5_body(&fragment, false),
                "[{case}] HTML5 invariant check failed for fragment: {fragment:?}"
            );
        }
    }

    #[test]
    fn svg_use_billion_laughs_chains_and_excess_use_elements_are_blocked() {
        let chained_defs = r##"<svg width="100" height="100">
            <defs>
                <symbol id="s0"><rect width="1" height="1"/></symbol>
                <symbol id="s1"><use href="#s0"/><use href="#s0"/><use href="#s0"/></symbol>
                <symbol id="s2"><use href="#s1"/><use href="#s1"/><use href="#s1"/></symbol>
            </defs>
            <use href="#s2"/>
            <use href="#s0"/>
        </svg>"##;
        let page = OriginalHtml::read(chained_defs);
        assert!(
            page.body.contains("<use href=\"#s0\"/>"),
            "direct leaf <use> should survive:\n{}",
            page.body
        );
        assert!(
            !page.body.contains("#s1") && !page.body.contains("#s2"),
            "chained <use> expansion bomb must be stripped:\n{}",
            page.body
        );

        let chained_groups = r##"<svg>
            <g id="g0"><circle r="2"/></g>
            <g id="g1"><use href="#g0"/><use href="#g0"/></g>
            <g id="g2"><use href="#g1"/><use href="#g1"/></g>
            <g id="self"><use href="#self"/></g>
            <use href="#g2"/>
        </svg>"##;
        let page_groups = OriginalHtml::read(chained_groups);
        assert!(
            !page_groups.body.contains("#g1")
                && !page_groups.body.contains("#g2")
                && !page_groups.body.contains("#self"),
            "group-based or cyclic <use> chaining must be stripped:\n{}",
            page_groups.body
        );

        let mut flat_bomb = String::from(r##"<svg><defs><path id="dot" d="M0 0h1v1z"/></defs>"##);
        for _ in 0..80 {
            flat_bomb.push_str(r##"<use href="#dot"/>"##);
        }
        flat_bomb.push_str("</svg>");
        let flat_page = OriginalHtml::read(&flat_bomb);
        assert_eq!(
            flat_page.body.matches("<use ").count(),
            MAX_SVG_USE_ELEMENTS,
            "excess <use> elements must be capped at {MAX_SVG_USE_ELEMENTS}"
        );
    }

    #[test]
    fn html_image_tag_is_treated_as_img_for_tracking_pixel_removal() {
        let page = OriginalHtml::read(
            r##"<image width="1" height="1" src="https://tracker.example/open.gif">
            <image src="https://cdn.example/photo.png" width="400" height="300" alt="Photo">"##,
        );

        assert!(
            !page.body.contains("tracker.example"),
            "1x1 <image> tracking pixel must be stripped:\n{}",
            page.body
        );
        assert!(
            page.body
                .contains("<img src=\"https://cdn.example/photo.png\""),
            "legitimate <image> should normalize to <img>:\n{}",
            page.body
        );
    }

    #[test]
    fn svg_xmlns_serializes_without_leading_colon_and_blocks_escaped_or_encoded_refs() {
        let page = OriginalHtml::read(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24">
                <defs>
                    <linearGradient id="grad"><stop offset="0%" stop-color="#111"/></linearGradient>
                    <g id="g0"><circle r="2"/></g>
                    <g id="g1"><use href="#g0"/><use href="#g0"/></g>
                </defs>
                <path fill="url(#grad)" d="M0 0h4v4z"/>
                <path fill="u\72 l(https://evil.test/a.svg#x)" d="M0 0h1v1z"/>
                <path stroke="url(\68 ttps://evil.test/b.svg#x)" d="M0 0h1v1z"/>
                <path clip-path="url(#\67)" d="M0 0h1v1z"/>
                <path filter="url(#%67)" d="M0 0h1v1z"/>
                <path style="fill:\75rl(https://evil.test/c.svg#x)" d="M0 0h1v1z"/>
                <use href="#g0"/>
                <use href="#%671"/>
                <use xlink:href="#%671"/>
                <use href="#does-not-exist"/>
            </svg>"##,
        );

        assert!(
            page.body.contains("xmlns=\"http://www.w3.org/2000/svg\""),
            "svg xmlns attribute must survive:\n{}",
            page.body
        );
        assert!(
            !page.body.contains(":xmlns"),
            "svg xmlns must not serialize with a leading colon:\n{}",
            page.body
        );
        assert!(
            page.body.contains("fill=\"url(#grad)\""),
            "local unescaped url(#grad) should survive:\n{}",
            page.body
        );
        assert!(
            page.body.contains("<use href=\"#g0\"/>"),
            "direct safe <use> should survive:\n{}",
            page.body
        );
        for gone in [
            "evil.test",
            "%67",
            "#\\67",
            "does-not-exist",
            "u\\72",
            "\\75rl",
        ] {
            assert!(
                !page.body.contains(gone),
                "{gone:?} must be stripped from SVG:\n{}",
                page.body
            );
        }
    }

    #[test]
    fn deeply_nested_html_and_svg_complete_on_512kb_stack() {
        let handle = std::thread::Builder::new()
            .name("pigeon-512kb-stack-test".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let empty_cids = std::collections::BTreeSet::new();
                for depth in [1_500usize, 6_000, 100_000] {
                    let div_html = format!(
                        "{}hello-div-{} {}",
                        "<div>".repeat(depth),
                        depth,
                        "</div>".repeat(depth)
                    );
                    let marker = format!("hello-div-{depth}");

                    let page = OriginalHtml::read(&div_html);
                    assert!(
                        page.body.contains(&marker),
                        "OriginalHtml::read lost inner text at div depth {depth}"
                    );
                    assert!(is_clean_html5_body(&page.body, true));

                    let fragment = sanitize_html_fragment(&div_html);
                    assert!(
                        fragment.contains(&marker),
                        "sanitize_html_fragment lost inner text at div depth {depth}"
                    );
                    assert!(is_clean_html5_body(&fragment, false));

                    let ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                        html: Some(&div_html),
                        plain_text: None,
                        known_cids: &empty_cids,
                        calendar_banner: None,
                    });
                    assert!(
                        ast.plain_search_text.contains(&marker),
                        "build_email_ast lost inner text at div depth {depth}"
                    );

                    let svg_html = format!(
                        "<svg>{}<text>hello-svg-{depth}</text>{}</svg>",
                        "<g>".repeat(depth),
                        "</g>".repeat(depth)
                    );
                    let svg_marker = format!("hello-svg-{depth}");

                    let svg_page = OriginalHtml::read(&svg_html);
                    assert!(
                        svg_page.body.contains(&svg_marker),
                        "OriginalHtml::read lost inner SVG text at depth {depth}"
                    );
                    assert!(is_clean_html5_body(&svg_page.body, true));

                    let svg_fragment = sanitize_html_fragment(&svg_html);
                    assert!(is_clean_html5_body(&svg_fragment, false));

                    let svg_ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                        html: Some(&svg_html),
                        plain_text: None,
                        known_cids: &empty_cids,
                        calendar_banner: None,
                    });
                    assert!(svg_ast.sanitized_html.is_some());
                }

                let mismatched = format!(
                    "{}{}after-mismatch",
                    "<div>".repeat(300),
                    "</span><div>".repeat(20_000)
                );
                let mismatched_page = OriginalHtml::read(&mismatched);
                assert!(mismatched_page.body.contains("after-mismatch"));
                assert!(is_clean_html5_body(&mismatched_page.body, true));

                let fake_self_closing = format!("{}self-close-text", "<div/>".repeat(20_000));
                let fake_self_closing_page = OriginalHtml::read(&fake_self_closing);
                assert!(fake_self_closing_page.body.contains("self-close-text"));
                assert!(is_clean_html5_body(&fake_self_closing_page.body, true));

                let deep_quotes = format!(
                    "{}quoted-leaf{}",
                    "<blockquote>".repeat(6_000),
                    "</blockquote>".repeat(6_000)
                );
                let quotes_ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                    html: Some(&deep_quotes),
                    plain_text: None,
                    known_cids: &empty_cids,
                    calendar_banner: None,
                });
                assert!(quotes_ast.plain_search_text.contains("quoted-leaf"));
                assert!(super::super::html_to_plain_text(&deep_quotes).contains("quoted-leaf"));
            })
            .expect("spawn 512 KB worker thread");

        handle
            .join()
            .expect("512 KB worker thread must complete without stack overflow or panic");
    }

    #[test]
    fn raw_text_foreign_breakout_at_depth_cap_never_panics() {
        let handle = std::thread::Builder::new()
            .name("pigeon-512kb-raw-text-test".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let exact_repros = [
                    format!(
                        "{}<math><textarea><div/><textarea>x</textarea><br>",
                        "<div>".repeat(251)
                    ),
                    format!(
                        "{}<svg><style><div/><style>x</style><br>",
                        "<div>".repeat(251)
                    ),
                ];

                for payload in &exact_repros {
                    for scripting_enabled in [false, true] {
                        let dom = ArenaDom::parse_with_scripting(payload, scripting_enabled);
                        assert!(!dom.nodes.is_empty());
                    }
                    let page = OriginalHtml::read(payload);
                    assert!(is_clean_html5_body(&page.body, true));
                    let parsed_tags = collect_html5_element_names(&page.body);
                    assert!(!parsed_tags.iter().any(|t| t == "textarea" || t == "style"));
                }

                let raw_tags = [
                    "style",
                    "script",
                    "textarea",
                    "title",
                    "xmp",
                    "iframe",
                    "noembed",
                    "noframes",
                    "noscript",
                    "plaintext",
                ];
                for depth in 250..=260 {
                    let prefix = "<div>".repeat(depth);
                    for foreign in ["math", "svg"] {
                        for raw_tag in raw_tags {
                            let payload = format!(
                                "{prefix}<{foreign}><{raw_tag}><div/><{raw_tag}>x</{raw_tag}><br>"
                            );
                            let dom_no_script = ArenaDom::parse_with_scripting(&payload, false);
                            let dom_script = ArenaDom::parse_with_scripting(&payload, true);
                            assert!(!dom_no_script.nodes.is_empty());
                            assert!(!dom_script.nodes.is_empty());
                        }
                    }
                }
            })
            .expect("spawn 512 KB raw-text worker thread");

        handle
            .join()
            .expect("raw-text foreign breakout cases must not panic");
    }

    #[test]
    fn plain_text_deep_quote_and_attribution_chains_complete_on_512kb_stack() {
        let handle = std::thread::Builder::new()
            .name("pigeon-512kb-plain-quote-test".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let empty_cids = std::collections::BTreeSet::new();
                let time_budget = if cfg!(debug_assertions) {
                    std::time::Duration::from_secs(10)
                } else {
                    std::time::Duration::from_secs(1)
                };

                let deep_chevrons = format!("{} leaf", ">".repeat(5_000));
                let start_chevrons = std::time::Instant::now();
                let chevron_ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                    html: None,
                    plain_text: Some(&deep_chevrons),
                    known_cids: &empty_cids,
                    calendar_banner: None,
                });
                assert!(
                    start_chevrons.elapsed() < time_budget,
                    "deep chevron quote parsing took too long: {:?}",
                    start_chevrons.elapsed()
                );
                assert!(chevron_ast.plain_search_text.contains("leaf"));

                let deep_attributions = format!("{}quoted-tail", "On a wrote:\n".repeat(5_000));
                let start_attr = std::time::Instant::now();
                let attr_ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                    html: None,
                    plain_text: Some(&deep_attributions),
                    known_cids: &empty_cids,
                    calendar_banner: None,
                });
                assert!(
                    start_attr.elapsed() < time_budget,
                    "deep attribution quote parsing took too long: {:?}",
                    start_attr.elapsed()
                );
                assert!(attr_ast.plain_search_text.contains("quoted-tail"));
            })
            .expect("spawn 512 KB plain-quote worker thread");

        handle
            .join()
            .expect("deep plain-text quote chains must not overflow 512 KB stack");
    }

    fn max_tree_depth(dom: &ArenaDom) -> usize {
        let mut max_depth = 0usize;
        let mut stack = vec![(0usize, 0usize)];
        while let Some((id, depth)) = stack.pop() {
            max_depth = max_depth.max(depth);
            for &child in &dom.node(id).children {
                stack.push((child, depth + 1));
            }
        }
        max_depth
    }

    #[test]
    fn pre_ammonia_depth_bypass_foster_parent_and_active_formatting_stay_bounded() {
        let handle = std::thread::Builder::new()
            .name("pigeon-512kb-amplification-test".into())
            .stack_size(512 * 1024)
            .spawn(|| {
                let empty_cids = std::collections::BTreeSet::new();
                let time_budget = if cfg!(debug_assertions) {
                    std::time::Duration::from_secs(30)
                } else {
                    std::time::Duration::from_secs(2)
                };

                let bypass_inputs = [
                    (
                        "bogus_end_div",
                        format!("{}ok", "<div></x>".repeat(20_000)),
                        true,
                    ),
                    (
                        "dotted_style_prefix",
                        format!("<style.x>{}ok", "<div>".repeat(20_000)),
                        true,
                    ),
                    (
                        "dotted_plaintext_prefix",
                        format!("<plaintext.x>{}ok", "<div>".repeat(20_000)),
                        true,
                    ),
                    (
                        "unclosed_quote_attr",
                        format!("<div a= b=\">{}ok", "<div>".repeat(20_000)),
                        true,
                    ),
                    (
                        "dotted_br_plus_hr",
                        format!("{}{}ok", "<br.x>".repeat(20_000), "<hr>".repeat(20_000)),
                        true,
                    ),
                    (
                        "math_mi_br_template",
                        format!(
                            "{}{}ok",
                            "<math><mi><br>".repeat(8_000),
                            "</template>".repeat(20_000)
                        ),
                        false,
                    ),
                    (
                        "table_td_close_div_template",
                        format!(
                            "{}{}ok",
                            "<div><table><td></div>".repeat(8_000),
                            "</template>".repeat(20_000)
                        ),
                        true,
                    ),
                    (
                        "dotted_div_end_tag",
                        format!("{}ok", "<div></div.x>".repeat(20_000)),
                        true,
                    ),
                    (
                        "quoted_close_attr",
                        format!("{}ok", "<div title=\"</\">".repeat(20_000)),
                        true,
                    ),
                    (
                        "bogus_end_b",
                        format!("{}ok", "<b></x>".repeat(20_000)),
                        true,
                    ),
                    (
                        "svg_breakout_self_close",
                        format!("<svg>{}ok", "<div/>".repeat(20_000)),
                        false,
                    ),
                ];
                for (label, payload, expect_in_ast) in &bypass_inputs {
                    let start_flat = std::time::Instant::now();
                    let flattened = super::super::dom::flatten_html_if_deep(payload);
                    let flat_elapsed = start_flat.elapsed();
                    assert!(
                        flat_elapsed < time_budget,
                        "[{label}] flatten_html_if_deep took too long: {flat_elapsed:?}"
                    );
                    let uncapped = ArenaDom::parse_with_scripting_uncapped(&flattened, false);
                    let depth = max_tree_depth(&uncapped);
                    assert!(
                        depth <= super::super::dom::MAX_DOM_DEPTH + 4,
                        "[{label}] flatten_html_if_deep uncapped depth {depth} exceeded {}",
                        super::super::dom::MAX_DOM_DEPTH + 4
                    );

                    let start_page = std::time::Instant::now();
                    let page = OriginalHtml::read(payload);
                    assert!(
                        start_page.elapsed() < time_budget,
                        "[{label}] OriginalHtml::read took too long: {:?}",
                        start_page.elapsed()
                    );
                    assert!(is_clean_html5_body(&page.body, true));

                    let start_fragment = std::time::Instant::now();
                    let fragment = sanitize_html_fragment(payload);
                    assert!(
                        start_fragment.elapsed() < time_budget,
                        "[{label}] sanitize_html_fragment took too long: {:?}",
                        start_fragment.elapsed()
                    );
                    assert!(is_clean_html5_body(&fragment, false));

                    let start_ast = std::time::Instant::now();
                    let ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                        html: Some(payload),
                        plain_text: None,
                        known_cids: &empty_cids,
                        calendar_banner: None,
                    });
                    assert!(
                        start_ast.elapsed() < time_budget,
                        "[{label}] build_email_ast took too long: {:?}",
                        start_ast.elapsed()
                    );
                    assert!(ast.sanitized_html.is_some());
                    if *expect_in_ast {
                        assert!(
                            page.body.contains("ok"),
                            "[{label}] OriginalHtml::read lost leaf text"
                        );
                        assert!(
                            ast.plain_search_text.contains("ok"),
                            "[{label}] build_email_ast lost leaf text"
                        );
                    }

                    let start_plain = std::time::Instant::now();
                    let plain = super::super::html_to_plain_text(payload);
                    assert!(
                        start_plain.elapsed() < time_budget,
                        "[{label}] html_to_plain_text took too long: {:?}",
                        start_plain.elapsed()
                    );
                    if *expect_in_ast {
                        assert!(
                            plain.contains("ok"),
                            "[{label}] html_to_plain_text lost leaf text"
                        );
                    }
                }

                for prefix in ["<br>".repeat(300), "<div>".repeat(300)] {
                    let xmp_html = format!("{prefix}<xmp>a < b</xmp>");
                    let ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                        html: Some(&xmp_html),
                        plain_text: None,
                        known_cids: &empty_cids,
                        calendar_banner: None,
                    });
                    let sanitized = ast.sanitized_html.as_deref().unwrap_or("");
                    assert!(sanitized.contains("a &lt; b"), "sanitized={sanitized:?}");
                    assert!(
                        !sanitized.contains("&amp;lt;"),
                        "double-escaped: {sanitized:?}"
                    );
                }

                let foster_html = format!("<table>{}", "<p>x".repeat(20_000));
                let start_foster = std::time::Instant::now();
                let foster_page = OriginalHtml::read(&foster_html);
                assert!(
                    start_foster.elapsed() < time_budget,
                    "foster-parent spam took too long: {:?}",
                    start_foster.elapsed()
                );
                assert!(is_clean_html5_body(&foster_page.body, true));

                let mut amp_html = String::from("<p>");
                for i in 0..250 {
                    amp_html.push_str(&format!("<b a={i}>"));
                }
                for _ in 0..16_000 {
                    amp_html.push_str("</p><p>x");
                }

                let start_amp_dom = std::time::Instant::now();
                let amp_dom = ArenaDom::parse_with_scripting(&amp_html, false);
                assert!(
                    start_amp_dom.elapsed() < time_budget,
                    "active-formatting DOM parse took too long: {:?}",
                    start_amp_dom.elapsed()
                );
                assert!(
                    amp_dom.nodes.len() <= 100_000,
                    "active-formatting amplification exceeded bound: {} > 100000",
                    amp_dom.nodes.len()
                );
                assert!(!amp_dom.truncated);

                let budget_html = "<p>x".repeat(super::super::dom::MAX_DOM_NODES / 2 + 1024);
                let budget_dom = ArenaDom::parse_with_scripting(&budget_html, false);
                assert!(
                    budget_dom.nodes.len() <= super::super::dom::MAX_DOM_NODES,
                    "DOM node budget exceeded: {} > {}",
                    budget_dom.nodes.len(),
                    super::super::dom::MAX_DOM_NODES
                );
                assert!(budget_dom.truncated);

                let start_amp_page = std::time::Instant::now();
                let amp_page = OriginalHtml::read(&amp_html);
                assert!(
                    start_amp_page.elapsed() < time_budget,
                    "OriginalHtml::read active-formatting amplification took too long: {:?}",
                    start_amp_page.elapsed()
                );
                assert!(amp_page.body.len() < 8 * 1024 * 1024);
                assert!(is_clean_html5_body(&amp_page.body, true));

                let start_amp_ast = std::time::Instant::now();
                let amp_ast = super::super::build_email_ast(&super::super::EmailBodyInput {
                    html: Some(&amp_html),
                    plain_text: None,
                    known_cids: &empty_cids,
                    calendar_banner: None,
                });
                assert!(
                    start_amp_ast.elapsed() < time_budget,
                    "build_email_ast active-formatting amplification took too long: {:?}",
                    start_amp_ast.elapsed()
                );
                assert!(
                    amp_ast
                        .sanitized_html
                        .as_deref()
                        .is_some_and(|html| html.len() < 8 * 1024 * 1024)
                );
            })
            .expect("spawn 512 KB amplification worker thread");

        handle
            .join()
            .expect("amplification and bypass cases must finish bounded on 512 KB stack");
    }

    #[test]
    fn sloppy_table_cells_and_trailing_formatting_preserve_tags() {
        let mut html = String::from("<table>");
        for i in 0..40 {
            html.push_str(&format!("<tr><td><font color=\"red\"><b>Row {i}</td></tr>"));
        }
        html.push_str("</table><p><b>after-bold</b> <i>after-italic</i></p>");

        let page = OriginalHtml::read(&html);
        assert_eq!(
            page.body.matches("<font ").count(),
            40,
            "all 40 table-cell <font> tags must survive"
        );
        assert_eq!(
            page.body.matches("<b>").count(),
            41,
            "all 40 cell <b> tags plus trailing <b> must survive"
        );
        assert!(page.body.contains("<b>after-bold</b>"));
        assert!(page.body.contains("<i>after-italic</i>"));
        assert!(is_clean_html5_body(&page.body, true));
    }

    #[test]
    fn dropped_active_formatting_end_tags_preserve_outer_formatting_and_table_scope() {
        let font_html = "<font face=Arial><font size=2><font color=navy><font color=red>A</font>B</font>C</font>D</font>E";
        let font_page = OriginalHtml::read(font_html);
        assert_eq!(
            font_page.body,
            "<font face=\"Arial\"><font size=\"2\"><font color=\"navy\">AB</font>C</font>D</font>E"
        );
        assert!(is_clean_html5_body(&font_page.body, true));

        let bold_html = "<b><b><b><b>A</b>B</b>C</b>D</b>E";
        let bold_page = OriginalHtml::read(bold_html);
        assert_eq!(bold_page.body, "<b><b><b>AB</b>C</b>D</b>E");
        assert!(is_clean_html5_body(&bold_page.body, true));

        let scoped_table_html =
            "<table><tbody><tr><td><b><b><b><b>X</td><td><b>Y</b>Z</td></tr></tbody></table>";
        let scoped_page = OriginalHtml::read(scoped_table_html);
        assert!(
            scoped_page.body.contains("<td><b>Y</b>Z</td>"),
            "unclosed dropped formatting opener in cell 1 must not consume cell 2's </b>: {}",
            scoped_page.body
        );
        assert!(is_clean_html5_body(&scoped_page.body, true));
    }

    #[test]
    fn large_6000_row_table_preserves_trailing_marker_across_all_readers() {
        let mut html = String::from(
            "<!doctype html><html><head><style>td { padding: 4px; }</style></head><body><table>",
        );
        for row in 0..6_000 {
            html.push_str("<tr>");
            for col in 0..6 {
                html.push_str(&format!("<td>R{row}C{col}</td>"));
            }
            html.push_str("</tr>");
        }
        html.push_str("</table><p>FINAL-PARAGRAPH-MARKER</p></body></html>");

        let page = OriginalHtml::read(&html);
        assert!(page.body.contains("R5999C5"));
        assert!(page.body.contains("FINAL-PARAGRAPH-MARKER"));
        assert!(page.css.contains("td { padding: 4px; }"));
        assert!(is_clean_html5_body(&page.body, true));

        let empty_cids = std::collections::BTreeSet::new();
        let ast = super::super::build_email_ast(&super::super::EmailBodyInput {
            html: Some(&html),
            plain_text: None,
            known_cids: &empty_cids,
            calendar_banner: None,
        });
        assert!(ast.plain_search_text.contains("R5999C5"));
        assert!(ast.plain_search_text.contains("FINAL-PARAGRAPH-MARKER"));

        let plain = super::super::html_to_plain_text(&html);
        assert!(plain.contains("R5999C5"));
        assert!(plain.contains("FINAL-PARAGRAPH-MARKER"));
    }

    #[test]
    fn uncapped_post_serialization_check_detects_forbidden_elements_past_depth_cap() {
        let deep_script = format!(
            "{}<script>alert(1)</script>{}",
            "<div>".repeat(400),
            "</div>".repeat(400)
        );
        assert!(!is_clean_html5_body(&deep_script, true));

        let deep_link = format!(
            "{}<link rel=\"preconnect\" href=\"https://evil.example\">{}",
            "<div>".repeat(400),
            "</div>".repeat(400)
        );
        assert!(!is_clean_html5_body(&deep_link, true));
    }
}
