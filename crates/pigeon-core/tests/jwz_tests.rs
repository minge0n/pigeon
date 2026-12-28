use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use pigeon_core::jwz::{
    JWZ_SUBJECT_FALLBACK_MIN_CHARS, JWZ_SUBJECT_FALLBACK_WINDOW_DAYS, JwzMessageInput,
    SubjectThreadCandidate, deterministic_thread_id, extract_ancestor_references,
    extract_normalized_references, is_subject_fallback_eligible, normalize_message_id_tokens,
    resolve_jwz_thread,
};
use pigeon_core::model::{AccountId, EmailAddress, ThreadId};
use proptest::prelude::*;

fn addr(email: &str) -> EmailAddress {
    EmailAddress::new(None::<String>, email)
}

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("valid timestamp")
}

#[derive(Debug, Clone)]
struct SimMessage {
    input: JwzMessageInput,
    folder: &'static str,
}

#[derive(Debug, Clone)]
struct SimThread {
    messages: Vec<(SimMessage, String)>,
}

fn simulate_cross_folder_ingestion(
    account_id: AccountId,
    messages: &[SimMessage],
) -> (BTreeMap<ThreadId, SimThread>, bool, bool) {
    let mut ref_index: BTreeMap<String, ThreadId> = BTreeMap::new();
    let mut threads: BTreeMap<ThreadId, SimThread> = BTreeMap::new();

    for msg in messages {
        let subject_candidates: Vec<SubjectThreadCandidate> = threads
            .iter()
            .filter_map(|(&tid, t)| {
                let latest = t.messages.iter().max_by_key(|(m, _)| m.input.sent_at)?;
                let mut participants = BTreeSet::new();
                for (m, _) in &t.messages {
                    for a in m.input.from.iter().chain(&m.input.to).chain(&m.input.cc) {
                        participants.insert(a.normalized_email());
                    }
                }
                Some(SubjectThreadCandidate {
                    thread_id: tid,
                    normalized_subject: pigeon_core::model::normalize_subject(
                        &latest.0.input.subject,
                    ),
                    participants,
                    last_message_at: latest.0.input.sent_at,
                })
            })
            .collect();

        let anchor = msg
            .input
            .references
            .first()
            .or(msg.input.in_reply_to.as_ref())
            .or(msg.input.rfc_message_id.as_ref())
            .cloned()
            .unwrap_or_else(|| msg.input.subject.clone());

        let resolution = resolve_jwz_thread(&msg.input, &ref_index, &subject_candidates, || {
            deterministic_thread_id(account_id, &anchor)
        });

        let canonical = resolution.canonical_thread_id;
        for sec in &resolution.merged_thread_ids {
            if let Some(sec_thread) = threads.remove(sec) {
                threads
                    .entry(canonical)
                    .or_insert_with(|| SimThread {
                        messages: Vec::new(),
                    })
                    .messages
                    .extend(sec_thread.messages);
            }
            for tid in ref_index.values_mut() {
                if tid == sec {
                    *tid = canonical;
                }
            }
        }

        let key = msg
            .input
            .rfc_message_id
            .clone()
            .unwrap_or_else(|| format!("msg-{}", msg.input.sent_at.timestamp()));
        threads
            .entry(canonical)
            .or_insert_with(|| SimThread {
                messages: Vec::new(),
            })
            .messages
            .push((msg.clone(), key));

        for r in resolution.reference_ids_to_index {
            ref_index.insert(r, canonical);
        }
    }

    let mut in_inbox = false;
    let mut has_non_trash = false;
    for t in threads.values() {
        for (m, _) in &t.messages {
            if m.folder == "INBOX" {
                in_inbox = true;
            }
            if m.folder != "Trash" && m.folder != "Spam" {
                has_non_trash = true;
            }
        }
    }
    let is_done_archived = !in_inbox && has_non_trash;
    (threads, in_inbox, is_done_archived)
}

#[test]
fn extracts_and_normalizes_multiple_whitespace_separated_references() {
    let refs = extract_normalized_references(
        Some("  <MSG-3@Example.COM> "),
        Some("<MSG-2@EXAMPLE.COM>"),
        &[
            "<MSG-1@Example.com> <MSG-2@example.com>".to_string(),
            "msg-1@example.com".to_string(),
        ],
    );
    assert_eq!(
        refs,
        vec![
            "<msg-3@example.com>",
            "<msg-2@example.com>",
            "<msg-1@example.com>",
        ]
    );
}

#[test]
fn out_of_order_child_before_parent_bridges_subthreads_deterministically() {
    let account_id = AccountId::from_uuid(uuid::Uuid::from_u128(42));
    let root = JwzMessageInput {
        rfc_message_id: Some("<root@example.com>".to_string()),
        in_reply_to: None,
        references: vec![],
        subject: "Q4 Architecture Review".to_string(),
        from: vec![addr("alice@example.com")],
        to: vec![addr("bob@example.com")],
        cc: vec![],
        sent_at: ts(0),
    };
    let child = JwzMessageInput {
        rfc_message_id: Some("<child@example.com>".to_string()),
        in_reply_to: Some("<root@example.com>".to_string()),
        references: vec!["<root@example.com>".to_string()],
        subject: "Re: Q4 Architecture Review".to_string(),
        from: vec![addr("bob@example.com")],
        to: vec![addr("alice@example.com")],
        cc: vec![],
        sent_at: ts(60),
    };
    let grandchild = JwzMessageInput {
        rfc_message_id: Some("<grandchild@example.com>".to_string()),
        in_reply_to: Some("<child@example.com>".to_string()),
        references: vec![
            "<root@example.com>".to_string(),
            "<child@example.com>".to_string(),
        ],
        subject: "Re: Q4 Architecture Review".to_string(),
        from: vec![addr("alice@example.com")],
        to: vec![addr("bob@example.com")],
        cc: vec![],
        sent_at: ts(120),
    };

    let forward = vec![
        SimMessage {
            input: root.clone(),
            folder: "Archive",
        },
        SimMessage {
            input: child.clone(),
            folder: "Sent",
        },
        SimMessage {
            input: grandchild.clone(),
            folder: "INBOX",
        },
    ];
    let reverse = vec![
        SimMessage {
            input: grandchild,
            folder: "INBOX",
        },
        SimMessage {
            input: child,
            folder: "Sent",
        },
        SimMessage {
            input: root,
            folder: "Archive",
        },
    ];

    let (t_fwd, in_inbox_fwd, done_fwd) = simulate_cross_folder_ingestion(account_id, &forward);
    let (t_rev, in_inbox_rev, done_rev) = simulate_cross_folder_ingestion(account_id, &reverse);

    assert_eq!(t_fwd.len(), 1);
    assert_eq!(t_rev.len(), 1);
    assert_eq!(
        t_fwd.keys().next().copied(),
        t_rev.keys().next().copied(),
        "reverse arrival order must converge to the exact same canonical ThreadId"
    );
    assert_eq!(in_inbox_fwd, in_inbox_rev);
    assert_eq!(done_fwd, done_rev);
}

#[test]
fn short_generic_subject_invoice_never_merges_without_headers() {
    assert_eq!(JWZ_SUBJECT_FALLBACK_MIN_CHARS, 12);
    assert_eq!(JWZ_SUBJECT_FALLBACK_WINDOW_DAYS, 14);

    let msg1 = JwzMessageInput {
        rfc_message_id: Some("<inv-1@vendor.com>".to_string()),
        in_reply_to: None,
        references: vec![],
        subject: "Invoice".to_string(),
        from: vec![addr("billing@vendor.com")],
        to: vec![addr("me@example.com")],
        cc: vec![],
        sent_at: ts(0),
    };
    let msg2 = JwzMessageInput {
        rfc_message_id: Some("<inv-2@vendor.com>".to_string()),
        in_reply_to: None,
        references: vec![],
        subject: "Re: Invoice".to_string(),
        from: vec![addr("billing@vendor.com")],
        to: vec![addr("me@example.com")],
        cc: vec![],
        sent_at: ts(3600),
    };

    assert!(!is_subject_fallback_eligible(&msg2));

    let tid1 = ThreadId::from_uuid(uuid::Uuid::from_u128(1));
    let tid2 = ThreadId::from_uuid(uuid::Uuid::from_u128(2));
    let candidates = vec![SubjectThreadCandidate {
        thread_id: tid1,
        normalized_subject: "invoice".to_string(),
        participants: BTreeSet::from([
            "billing@vendor.com".to_string(),
            "me@example.com".to_string(),
        ]),
        last_message_at: msg1.sent_at,
    }];

    let res = resolve_jwz_thread(&msg2, &BTreeMap::new(), &candidates, || tid2);
    assert_eq!(res.canonical_thread_id, tid2);
    assert!(res.is_new_thread);
}

#[test]
fn subject_fallback_respects_14_day_window_participant_overlap_and_header_precedence() {
    let tid1 = ThreadId::from_uuid(uuid::Uuid::from_u128(10));
    let tid2 = ThreadId::from_uuid(uuid::Uuid::from_u128(20));

    let candidate = SubjectThreadCandidate {
        thread_id: tid1,
        normalized_subject: "quarterly budget sync notes".to_string(),
        participants: BTreeSet::from([
            "alice@example.com".to_string(),
            "me@example.com".to_string(),
        ]),
        last_message_at: ts(0),
    };

    // Valid fallback: >= 12 chars, overlapping participant, within 14 days, no In-Reply-To/References.
    let eligible = JwzMessageInput {
        rfc_message_id: Some("<m-within@example.com>".to_string()),
        in_reply_to: None,
        references: vec![],
        subject: "Re: Quarterly Budget Sync Notes".to_string(),
        from: vec![addr("alice@example.com")],
        to: vec![addr("carol@example.com")],
        cc: vec![],
        sent_at: ts(0) + Duration::days(14),
    };
    let res = resolve_jwz_thread(
        &eligible,
        &BTreeMap::new(),
        std::slice::from_ref(&candidate),
        || tid2,
    );
    assert_eq!(res.canonical_thread_id, tid1);
    assert!(!res.is_new_thread);

    // Beyond 14 days: must NOT merge.
    let too_old = JwzMessageInput {
        sent_at: ts(0) + Duration::days(14) + Duration::seconds(1),
        ..eligible.clone()
    };
    let res_old = resolve_jwz_thread(
        &too_old,
        &BTreeMap::new(),
        std::slice::from_ref(&candidate),
        || tid2,
    );
    assert_eq!(res_old.canonical_thread_id, tid2);
    assert!(res_old.is_new_thread);

    // Non-overlapping participants: must NOT merge.
    let disjoint = JwzMessageInput {
        from: vec![addr("stranger@other.com")],
        to: vec![addr("someone@other.com")],
        ..eligible.clone()
    };
    let res_disjoint = resolve_jwz_thread(
        &disjoint,
        &BTreeMap::new(),
        std::slice::from_ref(&candidate),
        || tid2,
    );
    assert_eq!(res_disjoint.canonical_thread_id, tid2);
    assert!(res_disjoint.is_new_thread);

    // When In-Reply-To exists (even if unseen), must NOT fall back to subject merge.
    let with_header = JwzMessageInput {
        in_reply_to: Some("<unseen-parent@example.com>".to_string()),
        ..eligible
    };
    let res_header = resolve_jwz_thread(&with_header, &BTreeMap::new(), &[candidate], || tid2);
    assert_eq!(res_header.canonical_thread_id, tid2);
    assert!(res_header.is_new_thread);
}

#[test]
fn free_text_rfc822_in_reply_to_prose_produces_zero_tokens_and_never_merges_unrelated_threads() {
    assert!(
        normalize_message_id_tokens(r#"<your message of "Mon, 1 Jan 2026">"#).is_empty(),
        "bracketed RFC 822 prose with whitespace/quotes must yield zero tokens"
    );
    assert!(
        normalize_message_id_tokens("Your message of Mon, 1 Jan 2026").is_empty(),
        "unbracketed RFC 822 prose must yield zero tokens"
    );
    assert!(
        normalize_message_id_tokens("Your message from bob@example.com of Mon, 1 Jan 2026")
            .is_empty(),
        "prose mentioning an address must not extract that address as a message-ID"
    );
    assert_eq!(
        normalize_message_id_tokens("Your message of Mon, 1 Jan 2026 <real-id@example.com>"),
        vec!["<real-id@example.com>"]
    );
    assert_eq!(
        normalize_message_id_tokens("bare-1@example.com bare-2@example.com"),
        vec!["<bare-1@example.com>", "<bare-2@example.com>"]
    );
    assert!(
        extract_ancestor_references(Some(r#"<your message of "Mon, 1 Jan 2026">"#), &[]).is_empty()
    );

    let account_id = AccountId::from_uuid(uuid::Uuid::from_u128(0x822));
    let kernel = SimMessage {
        input: JwzMessageInput {
            rfc_message_id: Some("<kernel-1@example.com>".to_string()),
            in_reply_to: Some(r#"<your message of "Mon, 1 Jan 2026">"#.to_string()),
            references: vec![],
            subject: "Kernel build".to_string(),
            from: vec![addr("alice@example.com")],
            to: vec![addr("bob@example.com")],
            cc: vec![],
            sent_at: ts(0),
        },
        folder: "INBOX",
    };
    let lunch = SimMessage {
        input: JwzMessageInput {
            rfc_message_id: Some("<lunch-1@example.com>".to_string()),
            in_reply_to: Some("Your message of Mon, 1 Jan 2026".to_string()),
            references: vec![],
            subject: "Lunch friday".to_string(),
            from: vec![addr("carol@example.com")],
            to: vec![addr("bob@example.com")],
            cc: vec![],
            sent_at: ts(60),
        },
        folder: "INBOX",
    };

    let (threads, _, _) = simulate_cross_folder_ingestion(account_id, &[kernel, lunch]);
    assert_eq!(
        threads.len(),
        2,
        "unrelated threads with RFC 822 prose In-Reply-To headers must stay separate"
    );
}

proptest! {
    #[test]
    fn any_arrival_permutation_of_cross_folder_tree_converges_to_same_thread_and_flags(
        tree_size in 2usize..=7,
        perm_seed in any::<u64>(),
        folder_bits in proptest::collection::vec(0u8..3, 7),
    ) {
        let account_id = AccountId::from_uuid(uuid::Uuid::from_u128(999));
        let folders = ["INBOX", "Archive", "Sent"];

        let mut base_msgs = Vec::with_capacity(tree_size);
        let mut refs_by_idx: Vec<Vec<String>> = Vec::with_capacity(tree_size);

        for idx in 0..tree_size {
            let msg_id = format!("<node-{idx}@thread.example>");
            let (in_reply_to, references) = if idx == 0 {
                (None, Vec::new())
            } else {
                let parent_idx = (idx - 1) / 2;
                let parent_id = format!("<node-{parent_idx}@thread.example>");
                let mut chain = refs_by_idx[parent_idx].clone();
                chain.push(parent_id.clone());
                (Some(parent_id), chain)
            };
            refs_by_idx.push(references.clone());
            base_msgs.push(SimMessage {
                input: JwzMessageInput {
                    rfc_message_id: Some(msg_id),
                    in_reply_to,
                    references,
                    subject: if idx == 0 {
                        "Distributed Systems Sync".to_string()
                    } else {
                        "Re: Distributed Systems Sync".to_string()
                    },
                    from: vec![addr("alice@example.com")],
                    to: vec![addr("bob@example.com")],
                    cc: vec![],
                    sent_at: ts((idx as i64) * 300),
                },
                folder: folders[usize::from(folder_bits[idx])],
            });
        }

        let (canonical_threads, canonical_in_inbox, canonical_done) =
            simulate_cross_folder_ingestion(account_id, &base_msgs);
        prop_assert_eq!(canonical_threads.len(), 1);
        let expected_tid = *canonical_threads.keys().next().expect("one thread");

        // Deterministic Fisher-Yates shuffle driven by perm_seed.
        let mut permuted = base_msgs.clone();
        let mut state = perm_seed ^ 0x9E37_79B9_7F4A_7C15;
        for i in (1..permuted.len()).rev() {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let j = (state as usize) % (i + 1);
            permuted.swap(i, j);
        }

        let (perm_threads, perm_in_inbox, perm_done) =
            simulate_cross_folder_ingestion(account_id, &permuted);
        prop_assert_eq!(perm_threads.len(), 1);
        let actual_tid = *perm_threads.keys().next().expect("one thread");
        prop_assert_eq!(actual_tid, expected_tid);
        prop_assert_eq!(perm_in_inbox, canonical_in_inbox);
        prop_assert_eq!(perm_done, canonical_done);
    }
}
