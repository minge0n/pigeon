use gpui::{
    App, ElementId, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::components::menu::{MenuHint, MenuItem};
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::TypeScale;
use crate::utils::choseong::contains_with_choseong;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboboxOption {
    pub value: SharedString,
    pub label: SharedString,
    pub hint: Option<SharedString>,
    pub keywords: Option<SharedString>,
    pub disabled: bool,
}

impl ComboboxOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            hint: None,
            keywords: None,
            disabled: false,
        }
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn keywords(mut self, keywords: impl Into<SharedString>) -> Self {
        self.keywords = Some(keywords.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim();
        if q.is_empty() {
            return true;
        }
        contains_with_choseong(&self.label, q)
            || self
                .keywords
                .as_deref()
                .is_some_and(|kw| contains_with_choseong(kw, q))
    }
}

pub fn filter_combobox_options<'a>(
    options: &'a [ComboboxOption],
    query: &str,
) -> Vec<&'a ComboboxOption> {
    options.iter().filter(|opt| opt.matches(query)).collect()
}

type SelectHandler = Box<dyn Fn(&str, &mut Window, &mut App) + 'static>;
type CreateHandler = Box<dyn Fn(&str, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct ComboboxList {
    id_prefix: SharedString,
    options: Vec<ComboboxOption>,
    selected_values: Vec<String>,
    active_index: Option<usize>,
    create_query: Option<SharedString>,
    empty_text: SharedString,
    on_select: Option<std::rc::Rc<SelectHandler>>,
    on_create: Option<CreateHandler>,
}

impl ComboboxList {
    pub fn new<'a>(
        id_prefix: impl Into<SharedString>,
        options: impl IntoIterator<Item = &'a ComboboxOption>,
        selected_values: &[&str],
    ) -> Self {
        Self {
            id_prefix: id_prefix.into(),
            options: options.into_iter().cloned().collect(),
            selected_values: selected_values.iter().map(|s| (*s).to_string()).collect(),
            active_index: None,
            create_query: None,
            empty_text: "No matching items".into(),
            on_select: None,
            on_create: None,
        }
    }

    pub fn active_index(mut self, index: Option<usize>) -> Self {
        self.active_index = index;
        self
    }

    pub fn create_query(mut self, query: Option<impl Into<SharedString>>) -> Self {
        self.create_query = query.map(Into::into).filter(|q| !q.trim().is_empty());
        self
    }

    pub fn empty_text(mut self, text: impl Into<SharedString>) -> Self {
        self.empty_text = text.into();
        self
    }

    pub fn on_select(mut self, handler: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(std::rc::Rc::new(Box::new(handler)));
        self
    }

    pub fn on_create(mut self, handler: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_create = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ComboboxList {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut list = div().flex().flex_col().w_full().min_w_0();

        if self.options.is_empty() && self.create_query.is_none() {
            return list.child(
                div()
                    .py(px(16.0))
                    .px(px(10.0))
                    .text_center()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_3)
                    .child(self.empty_text),
            );
        }

        for (index, option) in self.options.iter().enumerate() {
            let selected = self
                .selected_values
                .iter()
                .any(|value| value == option.value.as_ref());
            let active = self.active_index == Some(index);
            let row_id = ElementId::Name(format!("{}-opt-{index}", self.id_prefix).into());

            let mut item = MenuItem::new(row_id, option.label.clone())
                .active(active)
                .selected(selected)
                .disabled(option.disabled);

            if let Some(hint) = &option.hint {
                item = item.hint(MenuHint::new(hint.clone()));
            }
            if selected {
                item = item.trailing(Icon::new(IconName::Check).size(15.0).color(colors.text_1));
            }
            if let Some(handler) = &self.on_select {
                let handler = handler.clone();
                let value = option.value.to_string();
                item = item.on_click(move |_, window, cx| handler(&value, window, cx));
            }

            list = list.child(item);
        }

        if let Some(query) = self.create_query {
            let exact = self
                .options
                .iter()
                .any(|o| o.label.eq_ignore_ascii_case(&query));
            if !exact {
                let create_id = ElementId::Name(format!("{}-create", self.id_prefix).into());
                let mut item =
                    MenuItem::new(create_id, format!("Create \"{query}\"")).icon(IconName::Plus);
                if let Some(handler) = self.on_create {
                    let q = query.to_string();
                    item = item.on_click(move |_, window, cx| handler(&q, window, cx));
                }
                list = list.child(item);
            }
        }

        list
    }
}
