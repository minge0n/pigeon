mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::Utc;
use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_connector::image_proxy::{ImageProxyConfig, RemoteImageProxy};
use pigeon_core::email_ast::{EmailBodyInput, build_email_ast};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, CalendarCapabilities, Collection,
    CollectionId, CollectionKind, EmailAddress, Message, MessageId, ProviderCapabilities,
    ProviderKind, SyncCursor, SystemRole, ThreadId,
};
use pigeon_store::{IngestMessage, MailSyncBatch, MemoryCredentialVault, PimStore, StoreConfig};
use pigeon_ui::{LaunchOptions, MailUiBackend, PigeonWorkspace, SqliteMailUiBackend};
use support::{Letter, Mailbox, StoredFile, open_workspace, shows};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn store_with_newsletter(directory: &std::path::Path, image_url: &str) -> (PimStore, MessageId) {
    let config = StoreConfig::new(directory.join("pim.sqlite3"), directory.join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@acme.dev".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");
    let inbox = CollectionId::new_v7();
    store
        .upsert_collection(&Collection {
            id: inbox,
            account_id,
            remote_id: "INBOX".to_string(),
            display_name: "Inbox".to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Inbox),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert collection");

    let message_id = MessageId::new_v7();
    let html = format!("<p>Hello</p><img src=\"{image_url}\" width=\"200\" height=\"80\">");
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(&html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert_eq!(ast.remote_image_urls, [image_url]);
    let relpath = store
        .blobs()
        .write_email_ast(account_id, message_id, &ast)
        .expect("write body");
    let now = Utc::now();
    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message: Message {
                        id: message_id,
                        thread_id: ThreadId::new_v7(),
                        account_id,
                        remote_id: "1".to_string(),
                        rfc_message_id: Some("<1@example.com>".to_string()),
                        header_fingerprint: "1".to_string(),
                        orphaned_at: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(Some("News"), "news@example.com")],
                        to: Vec::new(),
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Newsletter".to_string(),
                        novel_snippet: ast.novel_snippet.clone(),
                        plain_search_text: ast.plain_search_text.clone(),
                        sent_at: now,
                        received_at: now,
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: BodyCacheState::BodyCached,
                        sanitized_html_relpath: Some(relpath),
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: None,
                    collection_ids: vec![(inbox, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..MailSyncBatch::default()
            },
        )
        .expect("ingest message");
    (store, message_id)
}

fn wait_for_images(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        let loaded = workspace.read_with(cx, |ws, _| ws.reader().loaded_image_count());
        if loaded > 0 || Instant::now() > deadline {
            return loaded;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui::test]
async fn the_reader_fetches_a_remote_image_only_after_the_user_allows_it(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let server = runtime.block_on(async {
        let png = base64::engine::general_purpose::STANDARD
            .decode(PNG_BASE64)
            .expect("test image");
        let server = MockServer::start().await;
        Mock::given(path("/hero.png"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(png, "image/png"))
            .mount(&server)
            .await;
        server
    });
    let requests = || {
        let received = runtime.block_on(server.received_requests());
        received.expect("request log").len()
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let image_url = format!("{}/hero.png", server.uri());
    let (store, message_id) = store_with_newsletter(dir.path(), &image_url);
    let proxy = RemoteImageProxy::new(ImageProxyConfig {
        allow_insecure_localhost: true,
        ..ImageProxyConfig::default()
    })
    .expect("image proxy");
    let backend =
        Arc::new(SqliteMailUiBackend::new(store, runtime.handle().clone()).with_image_proxy(proxy));
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let ui_backend = backend.clone();
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(ui_backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("remote-images-banner").is_some());
    assert_eq!(requests(), 0, "opening the message contacts nobody");

    workspace.update(cx, |ws, cx| ws.allow_images_once(&[message_id], cx));
    assert_eq!(wait_for_images(&workspace, cx), 1);
    assert_eq!(requests(), 1);
    assert!(cx.debug_bounds("remote-images-banner").is_none());

    workspace.update(cx, |ws, cx| {
        ws.set_sender_images_allowed("News@Example.com", true, cx)
    });
    let preference = backend.sender_preference("news@example.com");
    assert!(preference.allow_remote_images, "the choice is stored");
}

/// An SVG can name files and network shares, which its renderer would open.
#[gpui::test]
fn a_picture_in_the_mail_is_drawn_and_an_svg_is_not(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG_BASE64)
        .expect("test image");
    let local_file = mailbox.dir.path().join("local.png");
    std::fs::write(&local_file, &png).expect("write");
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="99" height="99"><image href="file://{}" width="99" height="99"/></svg>"#,
        local_file.display()
    );
    let thread_id = mailbox.deliver(Letter {
        html: r#"<p>Hello</p><img src="cid:0@example.com" width="99"><img src="cid:1@example.com" width="99">"#,
        ..Letter::default()
    });
    let inline = |name, bytes| StoredFile {
        is_inline: true,
        ..StoredFile::downloaded(name, bytes)
    };
    let files = vec![
        inline("trap.svg", svg.as_bytes()),
        inline("photo.png", &png),
    ];
    mailbox.attach_to(thread_id, 0, files);
    let backend = mailbox.backend(cx);
    support::prefer_simplified_text(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    assert_eq!(wait_for_images(&workspace, cx), 1, "only the photo");
    assert!(
        shows(cx, "body-image-placeholder"),
        "the SVG is unavailable"
    );
}

#[gpui::test]
async fn original_html_keeps_the_styles_that_the_reader_leaves_out(cx: &mut TestAppContext) {
    let styled = "<html><head><style>.note{color:#333}</style></head>\
                  <body bgcolor=\"#ffffff\"><p class=\"note\">Hello</p></body></html>";
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter {
        html: styled,
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    let message = backend
        .load_thread_detail(thread_id)
        .expect("the thread")
        .messages
        .remove(0);
    let cleaned = message.ast.sanitized_html.expect("cleaned HTML");
    assert!(!cleaned.contains("color:#333"), "{cleaned}");
    let original = backend
        .load_original_html(message.message.id)
        .expect("the message is on this Mac");
    assert!(original.contains(".note{color:#333}"), "{original}");
    assert!(original.contains("bgcolor"), "{original}");
    assert_eq!(backend.load_original_html(MessageId::new_v7()), None);
}
