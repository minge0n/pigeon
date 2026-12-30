//! AI Chat reads an attachment that is not on this computer from the server of its account.

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::sync::Arc;

use chrono::Utc;
use pigeon_ai::AiChatSession;
use pigeon_core::mime::{OutgoingAttachment, OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::EmailAddress;
use pigeon_store::AiWorkspaceContext;
use pigeon_ui::bridge::ChatQuestion;
use pigeon_ui::{MailUiBackend, SqliteMailUiBackend, ThreadListQuery};
use serde_json::{Value, json};
use servers::imap_server::MailServer;
use servers::{ME, auth, eventually, imap_config, quiet_config};
use support::ai::{FakeAi, ai_on, says, uses};

fn mail_with_terms() -> Vec<u8> {
    build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some("<terms@example.com>".to_string()),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(None::<String>, "alice@example.com"),
        to: vec![EmailAddress::new(None::<String>, ME)],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Terms".to_string(),
        date: Some(Utc::now()),
        text_plain: "See the file".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: "terms.txt".to_string(),
            mime_type: "text/plain".to_string(),
            bytes: b"Payment is due in 30 days".to_vec(),
        }],
        calendar_part: None,
    })
    .expect("build message")
}

/// What the assistant learns when it reads the attachment.
async fn read_terms(backend: &SqliteMailUiBackend, ai: &FakeAi, thread_id: &str) -> Value {
    let arguments = json!({ "thread_id": thread_id, "filename": "terms.txt" });
    ai.will([uses("read_attachment", arguments), says("Done.")]);
    let question = ChatQuestion {
        text: "When do I pay?".to_string(),
        images: Vec::new(),
    };
    let turn = backend
        .ask_ai(
            AiChatSession::new(),
            question,
            AiWorkspaceContext::default(),
        )
        .expect("ask");
    turn.finish().await.expect("the turn ends");
    ai.tool_result("read_attachment").expect("a result")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attachment_is_downloaded_once_when_the_assistant_reads_it() {
    let server = MailServer::start().await;
    server.deliver("INBOX", mail_with_terms());
    let (_dir, store, account_id) = servers::open_store();
    store.set_ai_settings(&ai_on()).expect("settings");
    let ai = FakeAi::default();
    let backend = SqliteMailUiBackend::new(store.clone(), tokio::runtime::Handle::current())
        .with_ai_providers(Arc::new(ai.clone()));
    backend
        .spawn_imap_caldav_coordinator(
            account_id,
            imap_config(&server),
            auth(),
            None,
            quiet_config(),
        )
        .expect("start the account");
    backend.trigger_sync(Some(account_id)).expect("sync");
    let detail = eventually("the mail", || {
        let threads = backend.list_threads(&ThreadListQuery::default());
        let detail = backend.load_thread_detail(threads.first()?.id)?;
        Some(detail).filter(|detail| !detail.attachments.is_empty())
    })
    .await;
    let thread_id = detail.summary.id.to_string();
    let source = store
        .raw_eml_relpath(detail.messages[0].message.id)
        .expect("read message")
        .expect("the message is stored");
    store.blobs().delete_blob(&source).expect("delete message");
    let before = server.body_fetches();

    for _ in 0..2 {
        let read = read_terms(&backend, &ai, &thread_id).await;
        let content = read["content"].as_str().expect("text");
        assert!(content.contains("Payment is due in 30 days"), "{content}");
    }
    assert_eq!(server.body_fetches(), before + 1, "the file is kept");

    let kept = backend
        .stage_attachment_for_preview(detail.attachments[0].id)
        .expect("the file");
    std::fs::remove_file(kept.local_path).expect("delete the file");
    backend.remove_coordinator(account_id);
    let read = read_terms(&backend, &ai, &thread_id).await;
    assert!(read.to_string().contains("isn't connected"), "{read}");
}
