use std::sync::LazyLock;

use pigeon_connector::DetectedProvider;
use regex::Regex;

use crate::bridge::AccountServers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailProvider {
    Gmail,
    ICloud,
    Fastmail,
    Naver,
    Kakao,
    Daum,
    Yahoo,
    Zoho,
    Migadu,
    Purelymail,
    Outlook,
    NaverWorks,
    /// Servers the person types in.
    Manual,
}

/// How to connect to a domain, as its DNS records tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainHost {
    Provider(MailProvider),
    Servers(AccountServers),
    /// Proton Mail has no public servers. Its Bridge app runs them on this Mac.
    ProtonBridge,
}

impl From<DetectedProvider> for DomainHost {
    fn from(detected: DetectedProvider) -> Self {
        let provider = match detected {
            DetectedProvider::GoogleWorkspace => MailProvider::Gmail,
            DetectedProvider::ICloudCustomDomain => MailProvider::ICloud,
            DetectedProvider::Fastmail => MailProvider::Fastmail,
            DetectedProvider::Zoho => MailProvider::Zoho,
            DetectedProvider::Migadu => MailProvider::Migadu,
            DetectedProvider::Purelymail => MailProvider::Purelymail,
            DetectedProvider::Microsoft365 => MailProvider::Outlook,
            DetectedProvider::NaverWorks => MailProvider::NaverWorks,
            DetectedProvider::Naver => MailProvider::Naver,
            DetectedProvider::Kakao => MailProvider::Kakao,
            DetectedProvider::ProtonMail => return Self::ProtonBridge,
            DetectedProvider::DiscoveredServers {
                imap_host,
                imap_port,
                smtp_host,
                smtp_port,
                caldav_url,
            } => {
                return Self::Servers(AccountServers {
                    imap_host,
                    imap_port,
                    smtp_host,
                    smtp_port,
                    caldav_url,
                    username: None,
                });
            }
        };
        Self::Provider(provider)
    }
}

/// The addresses Proton Mail Bridge listens on unless they were changed there.
pub fn proton_bridge_servers() -> AccountServers {
    AccountServers {
        imap_host: "127.0.0.1".to_string(),
        imap_port: 1143,
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: 1025,
        caldav_url: None,
        username: None,
    }
}

/// Whether the address uses the provider's own domain, or one the provider hosts for its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressDomain {
    ProviderOwned,
    CustomerOwned,
}

const DOMAIN_PATTERNS: [(MailProvider, &str); 10] = [
    (MailProvider::Gmail, r"^(gmail\.com|googlemail\.com)$"),
    (MailProvider::ICloud, r"^(icloud\.com|me\.com|mac\.com)$"),
    (
        MailProvider::Fastmail,
        r"^(fastmail\.(com|fm|cn|co\.uk|com\.au|de|es|fr|im|in|jp|mx|net|nl|org|se|to|tw|uk|us)|messagingengine\.com|sent\.com|fea\.st)$",
    ),
    (MailProvider::Naver, r"^naver\.com$"),
    (MailProvider::Kakao, r"^kakao\.com$"),
    (MailProvider::Daum, r"^(daum\.net|hanmail\.net)$"),
    (
        MailProvider::Yahoo,
        r"^(yahoo\.(com|co\.kr|co\.jp|co\.uk)|ymail\.com)$",
    ),
    (MailProvider::Zoho, r"^(zoho\.com|zohomail\.com)$"),
    (MailProvider::Migadu, r"^migadu\.com$"),
    (MailProvider::Purelymail, r"^purelymail\.com$"),
];

/// Microsoft's own address domains, for which it only accepts OAuth sign-in.
const OAUTH_ONLY_PATTERN: &str = r"^((outlook|hotmail|live)\.(com|co|kr|jp|fr|de|es|it|nl|be|at|dk|ie|in|se|sg|th|cl|cz|hu|ph|pt|sa|sk)|(outlook|hotmail|live)\.com?\.[a-z]{2}|msn\.com|windowslive\.com|passport\.com)$";

static OAUTH_ONLY_MATCHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(OAUTH_ONLY_PATTERN).expect("the OAuth domain pattern is valid"));

static DOMAIN_MATCHERS: LazyLock<Vec<(MailProvider, Regex)>> = LazyLock::new(|| {
    DOMAIN_PATTERNS
        .into_iter()
        .map(|(provider, pattern)| {
            let regex = Regex::new(pattern).expect("provider domain patterns are valid");
            (provider, regex)
        })
        .collect()
});

/// Google's own domains, which its mail and calendar servers are named after.
const GOOGLE_DOMAINS: [&str; 4] = [
    "gmail.com",
    "googlemail.com",
    "google.com",
    "googleusercontent.com",
];

/// Whether Google hosts the mail of an account, as far as its address and servers tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleHosting {
    Known,
    /// Servers the person typed in, for a domain that could be anywhere.
    Possible,
    RuledOut,
}

impl GoogleHosting {
    pub fn of(email: &str, servers: &AccountServers) -> Self {
        let caldav = servers.caldav_url.as_deref();
        let caldav = caldav.and_then(|address| url::Url::parse(address).ok());
        let caldav_host = caldav.as_ref().and_then(url::Url::host_str);
        let is_google = [servers.imap_host.as_str(), servers.smtp_host.as_str()]
            .into_iter()
            .chain(caldav_host)
            .any(is_google_host);
        let known_provider = MailProvider::detect(email);
        if is_google || known_provider == Some(MailProvider::Gmail) {
            return Self::Known;
        }
        let is_elsewhere = known_provider.is_some()
            || needs_oauth(email)
            || MailProvider::for_imap_host(&servers.imap_host) != MailProvider::Manual;
        if is_elsewhere {
            Self::RuledOut
        } else {
            Self::Possible
        }
    }
}

pub(crate) fn is_google_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    GOOGLE_DOMAINS.into_iter().any(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

fn host_of(address: &str) -> Option<String> {
    let url = url::Url::parse(address).ok()?;
    url.host_str().map(str::to_lowercase)
}

/// Whether the calendar address that DNS named is on the domain of `email`, or is the one that
/// Pigeon knows for the provider of its mail. Anyone who can answer for DNS can name another host,
/// and that host would get the password.
pub(crate) fn is_expected_calendar(email: &str, servers: &AccountServers) -> bool {
    let Some(host) = servers.caldav_url.as_deref().and_then(host_of) else {
        return false;
    };
    let is_on_domain = email_domain(email).is_some_and(|domain| {
        host.strip_suffix(&domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    let known = MailProvider::for_imap_host(&servers.imap_host)
        .servers(email, AddressDomain::CustomerOwned)
        .caldav_url;
    is_on_domain || known.as_deref().and_then(host_of) == Some(host)
}

/// Whether the address is a personal Microsoft account, which no password can sign in to over IMAP.
/// Work and school accounts on a domain of their own are not.
pub fn needs_oauth(email: &str) -> bool {
    email_domain(email).is_some_and(|domain| OAUTH_ONLY_MATCHER.is_match(&domain))
}

/// The lowercase domain of a complete address, or `None` while the address is unfinished.
pub fn email_domain(email: &str) -> Option<String> {
    let (local, domain) = email.trim().rsplit_once('@')?;
    let has_empty_label = domain.split('.').any(str::is_empty);
    let is_complete = !local.is_empty()
        && !local.contains(['@', ' '])
        && domain.contains('.')
        && !domain.contains(char::is_whitespace)
        && !has_empty_label;
    is_complete.then(|| domain.to_lowercase())
}

impl MailProvider {
    /// Services that host mail for domains people own.
    pub const DOMAIN_HOSTS: [Self; 8] = [
        Self::Gmail,
        Self::ICloud,
        Self::Fastmail,
        Self::Zoho,
        Self::Migadu,
        Self::Purelymail,
        Self::Outlook,
        Self::NaverWorks,
    ];

    pub fn detect(email: &str) -> Option<Self> {
        let domain = email_domain(email)?;
        DOMAIN_MATCHERS
            .iter()
            .find(|(_, regex)| regex.is_match(&domain))
            .map(|(provider, _)| *provider)
    }

    /// The preset behind saved servers, or `Manual` for any other host.
    pub fn for_imap_host(host: &str) -> Self {
        DOMAIN_PATTERNS
            .into_iter()
            .map(|(provider, _)| provider)
            .chain([Self::Outlook, Self::NaverWorks])
            .find(|provider| {
                [AddressDomain::ProviderOwned, AddressDomain::CustomerOwned]
                    .into_iter()
                    .any(|domain| provider.servers("", domain).imap_host == host)
            })
            .unwrap_or(Self::Manual)
    }

    pub fn label(self, domain: AddressDomain) -> &'static str {
        match (self, domain) {
            (Self::Gmail, AddressDomain::CustomerOwned) => "Google Workspace",
            (Self::ICloud, AddressDomain::CustomerOwned) => "iCloud+ Custom Domain",
            (Self::Fastmail, AddressDomain::CustomerOwned) => "Fastmail Custom Domain",
            (Self::Zoho, AddressDomain::CustomerOwned) => "Zoho Workplace",
            (Self::Gmail, _) => "Gmail",
            (Self::ICloud, _) => "iCloud",
            (Self::Fastmail, _) => "Fastmail",
            (Self::Naver, _) => "Naver",
            (Self::Kakao, _) => "Kakao Mail",
            (Self::Daum, _) => "Daum Mail",
            (Self::Yahoo, _) => "Yahoo",
            (Self::Zoho, _) => "Zoho Mail",
            (Self::Migadu, _) => "Migadu",
            (Self::Purelymail, _) => "Purelymail",
            (Self::Outlook, _) => "Microsoft 365",
            (Self::NaverWorks, _) => "NAVER WORKS",
            (Self::Manual, _) => "Other Servers",
        }
    }

    pub fn services(self) -> &'static str {
        match self {
            Self::Gmail => "Gmail and Google Calendar",
            Self::ICloud => "iCloud Mail and Calendar",
            Self::Fastmail | Self::Yahoo | Self::Migadu | Self::Purelymail => "Mail and calendar",
            Self::Naver
            | Self::Kakao
            | Self::Daum
            | Self::Zoho
            | Self::Outlook
            | Self::NaverWorks => "Mail only",
            Self::Manual => "IMAP, SMTP, and CalDAV",
        }
    }

    /// What connects for an address that the provider was recognized from.
    pub fn detection_hint(self) -> String {
        match self {
            Self::Gmail | Self::ICloud => self.services().to_string(),
            _ => format!(
                "{}, {}",
                self.label(AddressDomain::ProviderOwned),
                self.services().to_lowercase()
            ),
        }
    }

    pub fn password_note(self) -> &'static str {
        match self {
            Self::Gmail => {
                "Use a 16-character app password. Turn on 2\u{2011}Step Verification first. To add Google Calendar, sign in with Google instead."
            }
            Self::ICloud => "Use an app-specific password, not your Apple Account password.",
            Self::Fastmail => "Use an app password with mail and calendar access.",
            Self::Naver => {
                "Use an application password. Turn on 2\u{2011}Step Verification, then IMAP in Naver Mail settings."
            }
            Self::Kakao => {
                "Use an app password. Turn on 2\u{2011}Step Verification, then IMAP in Kakao Mail settings."
            }
            Self::Daum => {
                "Use an app password from your Kakao Account. Turn on IMAP in Daum Mail settings too."
            }
            Self::Yahoo => "Use an app password, not your Yahoo password.",
            Self::Zoho => {
                "With two-factor authentication, use an app-specific password. Turn on IMAP in Zoho Mail settings too."
            }
            Self::Migadu => "Use this mailbox's password, not your Migadu admin password.",
            Self::Purelymail => {
                "With two-factor authentication, use an app password. Otherwise, use your account password."
            }
            Self::Outlook => {
                "Works only if your organization still allows IMAP with a password. Ask your administrator."
            }
            Self::NaverWorks => {
                "Use an app password from NAVER WORKS. Your administrator must allow IMAP."
            }
            Self::Manual => "Use an app password if your provider has them.",
        }
    }

    pub fn has_app_passwords(self) -> bool {
        !matches!(self, Self::Migadu | Self::Manual)
    }

    pub fn password_page(self) -> Option<&'static str> {
        match self {
            Self::Gmail => Some("https://myaccount.google.com/apppasswords"),
            Self::ICloud => Some("https://account.apple.com"),
            Self::Fastmail => Some("https://app.fastmail.com/settings/security"),
            Self::Naver => Some("https://nid.naver.com/user2/help/myInfoV2?m=viewSecurity"),
            Self::Kakao | Self::Daum => {
                Some("https://accounts.kakao.com/weblogin/account/security")
            }
            Self::Yahoo => Some("https://login.yahoo.com/myaccount/security/app-password/"),
            Self::Zoho => Some("https://accounts.zoho.com/home#security/app_password"),
            Self::Purelymail => Some("https://purelymail.com/manage/account"),
            Self::Migadu | Self::Outlook | Self::NaverWorks | Self::Manual => None,
        }
    }

    /// Apple signs in with the iCloud Mail address even when mail goes to a custom domain.
    pub fn needs_username(self, domain: AddressDomain) -> bool {
        self == Self::ICloud && domain == AddressDomain::CustomerOwned
    }

    pub fn servers(self, email: &str, domain: AddressDomain) -> AccountServers {
        let email = email.trim();
        let (imap_host, smtp_host, smtp_port) = match (self, domain) {
            (Self::Gmail, _) => ("imap.gmail.com", "smtp.gmail.com", 465),
            (Self::ICloud, _) => ("imap.mail.me.com", "smtp.mail.me.com", 587),
            (Self::Fastmail, _) => ("imap.fastmail.com", "smtp.fastmail.com", 465),
            (Self::Naver, _) => ("imap.naver.com", "smtp.naver.com", 465),
            (Self::Kakao, _) => ("imap.kakao.com", "smtp.kakao.com", 465),
            (Self::Daum, _) => ("imap.daum.net", "smtp.daum.net", 465),
            (Self::Yahoo, _) => ("imap.mail.yahoo.com", "smtp.mail.yahoo.com", 465),
            (Self::Zoho, AddressDomain::ProviderOwned) => ("imap.zoho.com", "smtp.zoho.com", 465),
            (Self::Zoho, AddressDomain::CustomerOwned) => {
                ("imappro.zoho.com", "smtppro.zoho.com", 465)
            }
            (Self::Migadu, _) => ("imap.migadu.com", "smtp.migadu.com", 465),
            (Self::Purelymail, _) => ("imap.purelymail.com", "smtp.purelymail.com", 465),
            (Self::Outlook, _) => ("outlook.office365.com", "smtp.office365.com", 587),
            (Self::NaverWorks, _) => ("imap.worksmobile.com", "smtp.worksmobile.com", 465),
            (Self::Manual, _) => ("", "", 465),
        };
        let caldav_url = match self {
            Self::ICloud => Some("https://caldav.icloud.com/".to_string()),
            Self::Fastmail => Some("https://caldav.fastmail.com/".to_string()),
            Self::Yahoo => Some("https://caldav.calendar.yahoo.com/".to_string()),
            Self::Migadu => Some("https://cdav.migadu.com/".to_string()),
            Self::Purelymail => Some("https://purelymail.com/webdav/".to_string()),
            // Google Calendar accepts only OAuth, so an app password cannot connect it.
            Self::Gmail
            | Self::Naver
            | Self::Kakao
            | Self::Daum
            | Self::Zoho
            | Self::Outlook
            | Self::NaverWorks
            | Self::Manual => None,
        };
        // Kakao signs in with the mail ID alone.
        let username = match self {
            Self::Kakao => email.split_once('@').map(|(local, _)| local.to_string()),
            _ => None,
        };
        AccountServers {
            imap_host: imap_host.to_string(),
            imap_port: 993,
            smtp_host: smtp_host.to_string(),
            smtp_port,
            caldav_url,
            username,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_match_their_provider_in_any_case_and_with_stray_spaces() {
        for (email, provider) in [
            ("min@gmail.com", MailProvider::Gmail),
            ("  Min@GoogleMail.COM ", MailProvider::Gmail),
            ("min@icloud.com", MailProvider::ICloud),
            ("min@me.com", MailProvider::ICloud),
            ("min@mac.com", MailProvider::ICloud),
            ("min@fastmail.com", MailProvider::Fastmail),
            ("min@fastmail.fm", MailProvider::Fastmail),
            ("min@fastmail.co.uk", MailProvider::Fastmail),
            ("min@naver.com", MailProvider::Naver),
            ("min@kakao.com", MailProvider::Kakao),
            ("min@daum.net", MailProvider::Daum),
            ("min@hanmail.net", MailProvider::Daum),
            ("min@yahoo.co.kr", MailProvider::Yahoo),
            ("min@ymail.com", MailProvider::Yahoo),
            ("min@zohomail.com", MailProvider::Zoho),
            ("min@migadu.com", MailProvider::Migadu),
            ("min@purelymail.com", MailProvider::Purelymail),
        ] {
            assert_eq!(MailProvider::detect(email), Some(provider), "{email}");
        }
    }

    #[test]
    fn lookalike_and_unfinished_addresses_match_nothing() {
        for email in [
            "ceo@acme.example",
            "min@gmail.com.example.org",
            "min@notgmail.com",
            "min@gmailxcom",
            "min@gmail",
            "@gmail.com",
            "gmail.com",
            "",
        ] {
            assert_eq!(MailProvider::detect(email), None, "{email}");
        }
    }

    #[test]
    fn personal_microsoft_addresses_need_oauth_and_match_no_preset() {
        for email in [
            "min@outlook.com",
            "Min@Hotmail.com",
            "min@live.com",
            "min@msn.com",
            "min@outlook.kr",
            "min@hotmail.co.uk",
            "min@live.nl",
        ] {
            assert!(needs_oauth(email), "{email}");
            assert_eq!(MailProvider::detect(email), None, "{email}");
        }
        for email in [
            "min@acme.example",
            "min@notoutlook.com",
            "min@outlook.com.example.org",
            "min@live.example",
            "min@gmail.com",
            "min@outlook",
        ] {
            assert!(!needs_oauth(email), "{email}");
        }
        assert_eq!(
            MailProvider::for_imap_host("outlook.office365.com"),
            MailProvider::Outlook,
            "a connected Microsoft 365 account keeps its preset"
        );
    }

    #[test]
    fn google_hosts_its_own_domains_and_no_lookalike() {
        let servers = |imap: &str, smtp: &str, caldav: Option<&str>| AccountServers {
            imap_host: imap.to_string(),
            smtp_host: smtp.to_string(),
            caldav_url: caldav.map(str::to_string),
            ..AccountServers::default()
        };
        let google_calendar = "https://apidata.googleusercontent.com/caldav/v2/me/user";
        for (email, servers, expected) in [
            (
                "min@googlemail.com",
                servers("imap.proxy.example", "smtp.proxy.example", None),
                GoogleHosting::Known,
            ),
            (
                "min@corp.io",
                servers("IMAP.GoogleMail.com", "smtp.corp.io", None),
                GoogleHosting::Known,
            ),
            (
                "min@corp.io",
                servers("imap.corp.io", "smtp-relay.gmail.com", None),
                GoogleHosting::Known,
            ),
            (
                "min@corp.io",
                servers("imap.corp.io", "smtp.corp.io", Some(google_calendar)),
                GoogleHosting::Known,
            ),
            (
                "min@corp.io",
                servers("imap.notgmail.com", "gmail.com.example.org", None),
                GoogleHosting::Possible,
            ),
            (
                "min@yahoo.com",
                servers("imap.proxy.example", "smtp.proxy.example", None),
                GoogleHosting::RuledOut,
            ),
            (
                "min@corp.io",
                servers("imap.fastmail.com", "smtp.fastmail.com", None),
                GoogleHosting::RuledOut,
            ),
            (
                "min@outlook.com",
                servers("imap.proxy.example", "smtp.proxy.example", None),
                GoogleHosting::RuledOut,
            ),
        ] {
            let found = GoogleHosting::of(email, &servers);
            assert_eq!(found, expected, "{email} on {servers:?}");
        }
    }

    #[test]
    fn a_calendar_host_is_expected_on_the_domain_or_at_the_provider_of_the_mail() {
        let is_expected = |imap: &str, caldav: &str| {
            let servers = AccountServers {
                imap_host: imap.to_string(),
                caldav_url: Some(caldav.to_string()),
                ..AccountServers::default()
            };
            is_expected_calendar("ceo@Acme.example", &servers)
        };
        for (imap, caldav) in [
            ("imap.acme.example", "https://acme.example"),
            ("imap.acme.example", "https://Dav.Acme.example:8443"),
            ("imap.fastmail.com", "https://caldav.fastmail.com"),
        ] {
            assert!(is_expected(imap, caldav), "{caldav}");
        }
        for (imap, caldav) in [
            ("imap.acme.example", "https://caldav.fastmail.com"),
            ("imap.acme.example", "https://notacme.example"),
            ("imap.acme.example", "https://acme.example.attacker.test"),
            ("imap.acme.example", "https://acme.example@attacker.test"),
            ("imap.gmail.com", "https://attacker.test"),
        ] {
            assert!(!is_expected(imap, caldav), "{caldav}");
        }
    }

    #[test]
    fn only_complete_addresses_have_a_domain() {
        assert_eq!(
            email_domain(" CEO@Acme.example "),
            Some("acme.example".to_string())
        );
        for unfinished in ["ceo@", "ceo@acme", "ceo@acme.", "a b@x.com", "a@b@x.com"] {
            assert_eq!(email_domain(unfinished), None, "{unfinished}");
        }
    }

    #[test]
    fn hosted_domains_get_the_addresses_and_names_their_host_expects() {
        let workspace =
            MailProvider::Gmail.servers("ceo@acme.example", AddressDomain::CustomerOwned);
        assert_eq!(workspace.imap_host, "imap.gmail.com");
        assert_eq!(
            workspace.caldav_url, None,
            "Google Calendar refuses app passwords"
        );
        assert_eq!(
            MailProvider::Zoho
                .servers("ceo@acme.example", AddressDomain::CustomerOwned)
                .imap_host,
            "imappro.zoho.com"
        );
        assert_eq!(
            MailProvider::Kakao
                .servers("min@kakao.com", AddressDomain::ProviderOwned)
                .username
                .as_deref(),
            Some("min")
        );
        assert!(MailProvider::ICloud.needs_username(AddressDomain::CustomerOwned));
        assert!(!MailProvider::ICloud.needs_username(AddressDomain::ProviderOwned));
    }

    #[test]
    fn a_host_found_in_dns_opens_the_servers_that_dns_names() {
        for (detected, expected_imap, expected_smtp) in [
            (
                DetectedProvider::GoogleWorkspace,
                "imap.gmail.com",
                "smtp.gmail.com",
            ),
            (
                DetectedProvider::ICloudCustomDomain,
                "imap.mail.me.com",
                "smtp.mail.me.com",
            ),
            (
                DetectedProvider::Fastmail,
                "imap.fastmail.com",
                "smtp.fastmail.com",
            ),
            (
                DetectedProvider::Zoho,
                "imappro.zoho.com",
                "smtppro.zoho.com",
            ),
            (
                DetectedProvider::Migadu,
                "imap.migadu.com",
                "smtp.migadu.com",
            ),
            (
                DetectedProvider::Purelymail,
                "imap.purelymail.com",
                "smtp.purelymail.com",
            ),
            (
                DetectedProvider::Microsoft365,
                "outlook.office365.com",
                "smtp.office365.com",
            ),
            (
                DetectedProvider::NaverWorks,
                "imap.worksmobile.com",
                "smtp.worksmobile.com",
            ),
            (DetectedProvider::Naver, "imap.naver.com", "smtp.naver.com"),
            (DetectedProvider::Kakao, "imap.kakao.com", "smtp.kakao.com"),
        ] {
            let DomainHost::Provider(provider) = DomainHost::from(detected) else {
                panic!("a hosted provider is a preset");
            };
            let preset = provider.servers("ceo@acme.example", AddressDomain::CustomerOwned);
            assert_eq!(
                (preset.imap_host.as_str(), preset.smtp_host.as_str()),
                (expected_imap, expected_smtp),
                "{provider:?}"
            );
            assert_eq!(
                MailProvider::for_imap_host(expected_imap),
                provider,
                "an account that is edited later keeps its preset"
            );
        }
    }
}
