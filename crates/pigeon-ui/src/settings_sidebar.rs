use gpui::{AnyElement, ClickEvent, Context, SharedString, Window, div, prelude::*, px};
use noon::utils::motion::HoverFade;
use noon::{FontWeight, Icon, IconName, NoonAppExt, Radius, TypeScale, mix_srgb};

use crate::chrome::{toolbar, toolbar_button, toolbar_group};
use crate::settings::{SETTINGS_GUTTER, SettingsTab, SettingsWindow};

const SIDEBAR_WIDTH: f32 = 208.0;
const ROW_HEIGHT: f32 = 32.0;

fn icon(tab: SettingsTab) -> IconName {
    match tab {
        SettingsTab::General => IconName::Settings,
        SettingsTab::Accounts => IconName::User,
        SettingsTab::Mail => IconName::Mail,
        SettingsTab::Calendar => IconName::Calendar,
        SettingsTab::Notifications => IconName::Bell,
        SettingsTab::Signatures => IconName::SquarePen,
        SettingsTab::Ai => IconName::Chat,
        SettingsTab::Privacy => IconName::Shield,
        SettingsTab::Shortcuts => IconName::Keyboard,
        SettingsTab::Developer => IconName::Code,
        SettingsTab::Advanced => IconName::Sliders,
    }
}

impl SettingsWindow {
    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let rows = self
            .tabs(cx)
            .into_iter()
            .map(|tab| self.render_sidebar_row(tab, cx));
        let rows: Vec<AnyElement> = rows.collect();
        div()
            .id("settings-sidebar")
            .debug_selector(|| "settings-sidebar".to_string())
            .role(gpui::Role::TabList)
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(colors.bg_sidebar)
            .border_r_1()
            .border_color(colors.border)
            // Room for the window buttons, which also moves the window.
            .child(toolbar("settings-titlebar", colors).border_b_0())
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_sidebar_row(&self, tab: SettingsTab, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let is_open = self.tab() == tab;
        let id = SharedString::from(format!("tab-{}", tab.label()));
        let selector = id.clone();
        let row = div()
            .id(id.clone())
            .debug_selector(move || selector.to_string())
            .role(gpui::Role::Tab)
            .aria_label(tab.label())
            .aria_selected(is_open)
            .h(px(ROW_HEIGHT))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(Radius::SM))
            .text_size(px(TypeScale::SM))
            .when(is_open, |el| el.font_weight(FontWeight::MEDIUM))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.select_tab(tab, window, cx)
            }));
        HoverFade::new(
            SharedString::from(format!("{id}-fade")),
            row,
            is_open,
            move |row, emphasis| {
                let ink = mix_srgb(colors.text_1, emphasis.strongest(), colors.text_2);
                row.bg(mix_srgb(
                    colors.surface_2,
                    emphasis.selected,
                    colors.tint.opacity(emphasis.hover),
                ))
                .text_color(ink)
                .child(Icon::new(icon(tab)).size(16.0).color(ink))
                .child(tab.label())
            },
        )
        .into_any_element()
    }

    /// Names what is open on the right. An account form also gets its way back here.
    pub(crate) fn render_pane_title(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let form = self.setup().map(|setup| {
            let title = setup.read(cx).title(cx);
            title.unwrap_or_else(|| SharedString::from("Add Account"))
        });
        let back = form.is_some().then(|| {
            let button = toolbar_button("setup-back", IconName::ChevronLeft)
                .tooltip("Back")
                .shortcut("esc")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.leave_account_step(window, cx)
                }));
            toolbar_group()
                .ml(px(-8.0))
                .debug_selector(|| "setup-back".to_string())
                .child(button)
        });
        toolbar("settings-toolbar", colors)
            .px(px(SETTINGS_GUTTER))
            .children(back)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::MD))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(form.unwrap_or_else(|| self.tab().label().into())),
            )
            .into_any_element()
    }

    fn leave_account_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(setup) = self.setup().cloned() {
            setup.update(cx, |setup, cx| setup.go_back(window, cx));
        }
    }
}
