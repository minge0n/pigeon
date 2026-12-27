use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Focusable, Hsla, Role, Stateful, Toggled,
    Window, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, ButtonVariant, Checkbox, Field, FontWeight, HelpText, Icon, IconName, Kbd,
    Label, NoonAppExt, Radius, TypeScale, composite_over, tooltip_view,
};
use pigeon_connector::microsoft_graph::MicrosoftOAuthScopes;
use pigeon_core::model::{Account, GoogleSignInServices, ProviderKind};

use crate::account_setup::{
    AccountField, AccountSetup, AccountSetupEvent, SetupProblem, SetupStep,
};
use crate::actions::ConfirmItem;
use crate::bridge::{BackendError, MailUiBackend, MicrosoftOAuthOutcome, MicrosoftOAuthRequest};
use crate::mail_provider::{MailProvider, needs_oauth};

const SERVICE_TILE_HEIGHT: f32 = 44.0;
const MARK_PANE: f32 = 5.5;
const MARK_GAP: f32 = 1.5;

/// The services that Microsoft connects for an account, or `None` for an account of another kind.
/// An account whose sign-in is missing from the Keychain has no services left.
pub(crate) fn microsoft_services(
    account: &Account,
    backend: &dyn MailUiBackend,
) -> Option<GoogleSignInServices> {
    let services = backend.microsoft_account_services(account.id);
    let is_microsoft = account.provider == ProviderKind::MicrosoftGraph || !services.is_empty();
    is_microsoft.then_some(services)
}

/// The four panes of Microsoft in one color.
pub(crate) fn microsoft_mark(color: Hsla) -> impl IntoElement {
    let pane = move || div().size(px(MARK_PANE)).bg(color);
    let row = move || div().flex().gap(px(MARK_GAP)).child(pane()).child(pane());
    div()
        .debug_selector(|| "microsoft-mark".to_string())
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(MARK_GAP))
        .child(row())
        .child(row())
}

/// A Noon button, primary or outlined, that starts with the Microsoft mark. Noon's own takes only
/// icons from its set.
pub(crate) fn microsoft_button(
    id: impl Into<ElementId>,
    label: &'static str,
    variant: ButtonVariant,
    size: ButtonSize,
    cx: &App,
) -> Stateful<gpui::Div> {
    let tokens = cx.noon();
    let colors = tokens.colors;
    let is_primary = variant == ButtonVariant::Primary;
    let (bg, hover_bg, text, border) = if is_primary {
        (
            colors.accent,
            colors.accent_hover,
            colors.accent_fg,
            colors.input_bg,
        )
    } else {
        (
            colors.input_bg,
            colors.surface_2,
            colors.text_1,
            colors.input,
        )
    };
    let gap = if size == ButtonSize::Xs { 4.0 } else { 6.0 };
    let focus_ring = tokens.shadows.focus_ring;
    let focus_bg = composite_over(bg, colors.bg);
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .h(px(size.height_px()))
        .pl(px(size.padding_x_px() - 2.0))
        .pr(px(size.padding_x_px()))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(gap))
        .rounded(px(Radius::FULL))
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(text)
        .text_size(px(size.font_size_px()))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .focus_visible(move |style| style.bg(focus_bg).shadow(focus_ring))
        .child(microsoft_mark(text))
        .child(label)
        .when(is_primary, |el| el.child(Kbd::new("↵").inverted(true)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicrosoftService {
    Mail,
    Calendar,
}

impl MicrosoftService {
    pub(crate) const ALL: [Self; 2] = [Self::Mail, Self::Calendar];

    fn label(self) -> &'static str {
        match self {
            Self::Mail => "Mail",
            Self::Calendar => "Calendar",
        }
    }

    pub(crate) fn product(self) -> &'static str {
        match self {
            Self::Mail => "Outlook Mail",
            Self::Calendar => "Outlook Calendar",
        }
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::Mail => IconName::Mail,
            Self::Calendar => IconName::Calendar,
        }
    }

    fn tile_selector(self) -> &'static str {
        match self {
            Self::Mail => "microsoft-service-mail",
            Self::Calendar => "microsoft-service-calendar",
        }
    }

    pub(crate) fn is_in(self, services: GoogleSignInServices) -> bool {
        match self {
            Self::Mail => services.mail,
            Self::Calendar => services.calendar,
        }
    }

    /// `None` when nothing would be left to sign in to.
    fn toggled_in(self, scopes: MicrosoftOAuthScopes) -> Option<MicrosoftOAuthScopes> {
        let services = scopes.services();
        MicrosoftOAuthScopes::from_services(match self {
            Self::Mail => GoogleSignInServices {
                mail: !services.mail,
                ..services
            },
            Self::Calendar => GoogleSignInServices {
                calendar: !services.calendar,
                ..services
            },
        })
    }

    /// What to ask Microsoft for when this service joins the ones in `connected`. The new sign-in
    /// replaces the saved one, so it must cover them too.
    fn scopes_with(self, connected: GoogleSignInServices) -> MicrosoftOAuthScopes {
        match self {
            Self::Mail if connected.calendar => MicrosoftOAuthScopes::MailAndCalendar,
            Self::Mail => MicrosoftOAuthScopes::MailOnly,
            Self::Calendar if connected.mail => MicrosoftOAuthScopes::MailAndCalendar,
            Self::Calendar => MicrosoftOAuthScopes::CalendarOnly,
        }
    }
}

fn new_account_help(scopes: MicrosoftOAuthScopes, offers_password: bool) -> &'static str {
    match scopes {
        MicrosoftOAuthScopes::MailAndCalendar if offers_password => {
            "Microsoft sign-in connects Outlook Mail and Outlook Calendar. IMAP connects mail only."
        }
        MicrosoftOAuthScopes::MailAndCalendar => {
            "Microsoft sign-in connects Outlook Mail and Outlook Calendar."
        }
        MicrosoftOAuthScopes::MailOnly => {
            "Microsoft sign-in connects Outlook Mail only. You can add Outlook Calendar anytime in Settings."
        }
        MicrosoftOAuthScopes::CalendarOnly => {
            "Microsoft sign-in connects Outlook Calendar only. You can add Outlook Mail anytime in Settings."
        }
    }
}

fn waiting_status(scopes: MicrosoftOAuthScopes) -> &'static str {
    match scopes {
        MicrosoftOAuthScopes::MailAndCalendar => "Connect Outlook in your browser…",
        MicrosoftOAuthScopes::MailOnly => "Connect Outlook Mail in your browser…",
        MicrosoftOAuthScopes::CalendarOnly => "Connect Outlook Calendar in your browser…",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicrosoftMethod {
    Browser,
    Password,
}

/// What signing in with Microsoft is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicrosoftGoal {
    NewAccount,
    Reconnect,
    /// One more service of a connected account.
    Connect(MicrosoftService),
}

pub(crate) struct MicrosoftSignIn {
    pub(crate) method: MicrosoftMethod,
    pub(crate) goal: MicrosoftGoal,
    /// The services to ask Microsoft for.
    scopes: MicrosoftOAuthScopes,
    /// The services that sign in with Microsoft already.
    connected: GoogleSignInServices,
}

impl MicrosoftSignIn {
    /// `None` in a build that has no Microsoft client to sign in with.
    pub(crate) fn for_new_account(backend: &dyn MailUiBackend) -> Option<Self> {
        backend.microsoft_sign_in_configured().then_some(Self {
            method: MicrosoftMethod::Browser,
            goal: MicrosoftGoal::NewAccount,
            scopes: MicrosoftOAuthScopes::MailAndCalendar,
            connected: GoogleSignInServices {
                mail: false,
                calendar: false,
            },
        })
    }

    /// `None` for an account that does not sign in with Microsoft.
    pub(crate) fn for_account(account: &Account, backend: &dyn MailUiBackend) -> Option<Self> {
        let connected = microsoft_services(account, backend)?;
        Some(Self {
            method: MicrosoftMethod::Browser,
            goal: MicrosoftGoal::Reconnect,
            scopes: backend.microsoft_reconnect_scopes(account.id),
            connected,
        })
    }
}

impl AccountSetup {
    /// Microsoft sign-in, while the form is about a Microsoft account.
    fn shown_microsoft(&self) -> Option<&MicrosoftSignIn> {
        self.microsoft
            .as_ref()
            .filter(|_| self.step() == SetupStep::SignIn(MailProvider::Outlook))
    }

    /// What the form asks Microsoft for in the browser.
    pub(crate) fn microsoft_browser_goal(&self) -> Option<MicrosoftGoal> {
        self.shown_microsoft()
            .filter(|microsoft| microsoft.method == MicrosoftMethod::Browser)
            .map(|microsoft| microsoft.goal)
    }

    /// Whether the form shows the password that was chosen over Microsoft sign-in.
    pub(crate) fn left_microsoft_sign_in(&self) -> bool {
        self.shown_microsoft()
            .is_some_and(|microsoft| microsoft.method == MicrosoftMethod::Password)
    }

    pub(crate) fn choose_microsoft_method(
        &mut self,
        method: MicrosoftMethod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(microsoft) = &mut self.microsoft {
            microsoft.method = method;
        }
        self.problem = None;
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Shows Microsoft sign-in for one service of a connected account.
    pub(crate) fn ask_for_microsoft_service(
        &mut self,
        service: MicrosoftService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(microsoft) = &mut self.microsoft {
            microsoft.goal = MicrosoftGoal::Connect(service);
            microsoft.scopes = service.scopes_with(microsoft.connected);
        }
        self.choose_microsoft_method(MicrosoftMethod::Browser, window, cx);
    }

    /// The last service stays chosen, because there would be nothing to sign in to.
    fn toggle_microsoft_service(&mut self, service: MicrosoftService, cx: &mut Context<Self>) {
        let Some(microsoft) = &mut self.microsoft else {
            return;
        };
        let Some(scopes) = service.toggled_in(microsoft.scopes) else {
            return;
        };
        microsoft.scopes = scopes;
        self.problem = None;
        cx.notify();
    }

    /// Opens Microsoft in the browser and waits until the user is done there.
    pub fn sign_in_with_microsoft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_verifying() {
            return;
        }
        let Some(scopes) = self.microsoft.as_ref().map(|microsoft| microsoft.scopes) else {
            return;
        };
        let email = self.email(cx);
        let start = match &self.editing {
            None => self
                .backend
                .begin_microsoft_sign_in(Some(email), scopes.services()),
            Some(account) => self.backend.start_microsoft_oauth(MicrosoftOAuthRequest {
                account_id: Some(account.id),
                email,
                custom_client: None,
                scopes,
            }),
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let session = start.await?;
                cx.update(|_, cx| cx.open_url(&session.authorize_url)).ok();
                session.completion.await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_microsoft_sign_in(outcome, window, cx)
            })
            .ok();
        });
        self.wait_for(waiting_status(scopes), task, window, cx);
    }

    fn finish_microsoft_sign_in(
        &mut self,
        outcome: Result<MicrosoftOAuthOutcome, BackendError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_waiting();
        let connected = outcome.and_then(|outcome| match &self.editing {
            // The backend gave the account its new sign-in already.
            Some(account) => Ok(AccountSetupEvent::AccountUpdated(account.clone())),
            // Microsoft may know the account by another address than the one that was typed.
            None => self
                .backend
                .add_microsoft_oauth_account_with_services(
                    outcome.display_name.unwrap_or_default(),
                    outcome.email,
                    outcome.credentials,
                    outcome.services,
                )
                .map(AccountSetupEvent::AccountAdded),
        });
        match connected {
            Ok(event) => cx.emit(event),
            Err(err) => {
                self.report_microsoft_problem(Some("Microsoft sign-in failed"), err, window, cx)
            }
        }
        cx.notify();
    }

    /// Saves the names of a Microsoft account. It has no servers and no password to save.
    pub(crate) fn save_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account_id) = self.editing.as_ref().map(|account| account.id) else {
            return;
        };
        let text = |field| self.input(field).read(cx).text().trim().to_string();
        let saved = self.backend.update_account_identity(
            account_id,
            text(AccountField::DisplayName),
            Some(text(AccountField::SendAsName)),
        );
        match saved {
            Ok(account) => cx.emit(AccountSetupEvent::AccountUpdated(account)),
            Err(err) => self.report_microsoft_problem(None, err, window, cx),
        }
        cx.notify();
    }

    fn report_microsoft_problem(
        &mut self,
        title: Option<&'static str>,
        err: BackendError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.problem = Some(SetupProblem {
            title,
            message: err.message().to_string().into(),
            mail_only_request: None,
        });
        self.focus_handle(cx).focus(window, cx);
    }

    /// The way back to Microsoft sign-in from the password form.
    pub(crate) fn render_microsoft_sign_in_link(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.left_microsoft_sign_in().then(|| {
            div()
                .debug_selector(|| "back-to-microsoft".to_string())
                .flex()
                .child(
                    Button::outline("back-to-microsoft", "Sign in with Microsoft instead")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.choose_microsoft_method(MicrosoftMethod::Browser, window, cx)
                        })),
                )
                .into_any_element()
        })
    }

    fn render_microsoft_service_tile(
        &self,
        service: MicrosoftService,
        scopes: MicrosoftOAuthScopes,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let focus_ring = tokens.shadows.focus_ring;
        let is_chosen = service.is_in(scopes.services());
        let is_last = service.toggled_in(scopes).is_none();
        let (text, icon, border) = if is_chosen {
            (colors.text_1, colors.text_1, colors.border_strong)
        } else {
            (colors.text_2, colors.text_3, colors.border)
        };
        let tile = div()
            .id(service.tile_selector())
            .debug_selector(move || service.tile_selector().to_string())
            .role(Role::CheckBox)
            .aria_label(service.label())
            .aria_toggled(if is_chosen {
                Toggled::True
            } else {
                Toggled::False
            })
            .flex_1()
            .min_w_0()
            .h(px(SERVICE_TILE_HEIGHT))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(border)
            .bg(colors.bg)
            .child(Icon::new(service.icon()).size(16.0).color(icon))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child(service.label()),
            )
            .child(
                Checkbox::new("microsoft-service-check")
                    .checked(is_chosen)
                    .disabled(is_last),
            );
        if is_last {
            let reason = "Keep at least one selected";
            return tile
                .aria_description(reason)
                .cursor_not_allowed()
                .tooltip(move |_, cx| tooltip_view(reason, None, cx))
                .into_any_element();
        }
        tile.tab_index(0)
            .focus_visible(move |style| style.shadow(focus_ring))
            .cursor_pointer()
            .hover(move |style| style.bg(colors.surface_2))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.toggle_microsoft_service(service, cx)
            }))
            // As in any form, Space changes the choice and Enter goes on with it.
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.submit(window, cx)))
            .into_any_element()
    }

    pub(crate) fn render_microsoft_sign_in(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(microsoft) = &self.microsoft else {
            return div().into_any_element();
        };
        let scopes = microsoft.scopes;
        let sign_in = |id: &'static str, label: &'static str, variant: ButtonVariant| {
            div().debug_selector(move || id.to_string()).child(
                microsoft_button(id, label, variant, ButtonSize::Md, cx)
                    .w_full()
                    .tab_index(0)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.sign_in_with_microsoft(window, cx)
                    })),
            )
        };
        let choices = div().flex().flex_col().gap(px(12.0));
        match microsoft.goal {
            MicrosoftGoal::NewAccount => {
                let tiles = MicrosoftService::ALL
                    .map(|service| self.render_microsoft_service_tile(service, scopes, cx));
                let services = Field::new()
                    .label(Label::new("Services"))
                    .control(div().flex().gap(px(8.0)).children(tiles));
                // Microsoft refuses every password for the addresses it owns.
                let offers_password = !needs_oauth(&self.email(cx));
                let password_label = if scopes.includes_mail() {
                    "Use IMAP / App Password instead"
                } else {
                    "Use IMAP / App Password for Mail instead"
                };
                let help = new_account_help(scopes, offers_password);
                choices
                    .child(div().pb(px(8.0)).child(services))
                    .child(sign_in(
                        "sign-in-with-microsoft",
                        "Sign in with Microsoft",
                        ButtonVariant::Primary,
                    ))
                    .when(offers_password, |el| {
                        el.child(
                            div()
                                .debug_selector(|| "use-imap-password".to_string())
                                .child(
                                    Button::outline("use-imap-password", password_label)
                                        .block(true)
                                        .tab_stop(true)
                                        .on_click(cx.listener(
                                            |this, _: &ClickEvent, window, cx| {
                                                this.choose_microsoft_method(
                                                    MicrosoftMethod::Password,
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                ),
                        )
                    })
                    .child(
                        div()
                            .debug_selector(move || help.to_string())
                            .child(HelpText::new(help)),
                    )
            }
            MicrosoftGoal::Reconnect => {
                choices.children(self.render_name_fields()).child(sign_in(
                    "reconnect-microsoft",
                    "Reconnect Microsoft…",
                    ButtonVariant::Outline,
                ))
            }
            MicrosoftGoal::Connect(service) => {
                let (id, label) = match service {
                    MicrosoftService::Mail => ("connect-outlook-mail", "Connect Outlook Mail"),
                    MicrosoftService::Calendar => {
                        ("connect-outlook-calendar", "Connect Outlook Calendar")
                    }
                };
                choices
                    .child(sign_in(id, label, ButtonVariant::Primary))
                    .when(scopes == MicrosoftOAuthScopes::MailAndCalendar, |el| {
                        el.child(HelpText::new(
                            "Microsoft asks about Outlook Mail and Outlook Calendar together, so both stay connected.",
                        ))
                    })
            }
        }
        .into_any_element()
    }
}
