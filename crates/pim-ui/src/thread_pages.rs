use std::collections::HashSet;
use std::sync::Arc;

use gpui::{Context, Task};
use pim_core::model::{InboxFilterMode, ThreadId, ThreadSummary};
use pim_store::{ThreadListPage, ThreadPageCursor};

use crate::bridge::{MailUiBackend, MailboxScope, ThreadListQuery};
use crate::thread_list::{CompletingThread, MailFolder};
use crate::workspace::PigeonWorkspace;

/// How close to the last loaded row scrolling gets before the next page is read.
const PREFETCH_ROWS: usize = 40;
/// A folder that shows only part of its mail, such as Starred, reads pages until it has this many
/// new rows.
const MIN_NEW_ROWS: usize = 40;

/// What a thread list shows: the mail the backend lists, and what the view itself leaves out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Listing {
    pub(crate) query: ThreadListQuery,
    pub(crate) folder: MailFolder,
    /// Initial consonants to look for, which no index holds.
    pub(crate) initials: String,
}

impl Listing {
    pub(crate) fn is_search(&self) -> bool {
        !self.query.free_text.is_empty()
    }

    fn shows(&self, thread: &ThreadSummary) -> bool {
        self.folder.keeps(thread) && has_initials(thread, &self.initials)
    }

    /// Whether the list has `thread` below the row that `cursor` names.
    fn is_after(&self, thread: &ThreadSummary, cursor: &ThreadPageCursor) -> bool {
        let is_newest_first = match self.query.scope {
            MailboxScope::UnifiedSnoozed => {
                return (thread.snoozed_until, thread.id)
                    > (cursor.snoozed_until, cursor.thread_id);
            }
            MailboxScope::UnifiedDone | MailboxScope::UnifiedTrash => true,
            MailboxScope::UnifiedInbox | MailboxScope::AccountInbox(_) => {
                self.query.inbox_filter == InboxFilterMode::DoneOnly
            }
            _ => false,
        };
        let is_older =
            (thread.last_message_at, thread.id) < (cursor.last_message_at, cursor.thread_id);
        if is_newest_first || thread.is_pinned == cursor.is_pinned {
            is_older
        } else {
            cursor.is_pinned
        }
    }
}

fn has_initials(thread: &ThreadSummary, initials: &str) -> bool {
    if initials.is_empty() {
        return true;
    }
    let names = thread.participants_preview.iter().flat_map(|address| {
        let name = address.name.as_deref().into_iter();
        name.chain(std::iter::once(address.email.as_str()))
    });
    [thread.subject.as_str(), thread.snippet.as_str()]
        .into_iter()
        .chain(names)
        .any(|text| noon::utils::choseong::contains_with_choseong(text, initials))
}

/// How far a background read goes.
#[derive(Debug, Clone, Copy)]
enum Goal {
    MoreRows(usize),
    Thread(ThreadId),
}

/// How much of the current list is loaded.
#[derive(Debug, Default)]
pub(crate) struct ThreadPages {
    listing: Listing,
    next_cursor: Option<ThreadPageCursor>,
    loading: Option<Task<()>>,
    /// A thread that was opened from elsewhere. It stays open while the list is read down to it.
    revealing: Option<ThreadId>,
    /// How many rows the list had when the servers were last asked for older mail.
    asked_for_older_at: Option<usize>,
}

struct ReadPages {
    threads: Vec<ThreadSummary>,
    next_cursor: Option<ThreadPageCursor>,
}

fn read_pages(
    backend: &dyn MailUiBackend,
    listing: &Listing,
    start: ThreadPageCursor,
    goal: Goal,
) -> ReadPages {
    let mut read = ReadPages {
        threads: Vec::new(),
        next_cursor: Some(start),
    };
    while let Some(cursor) = read.next_cursor.take() {
        let ThreadListPage { items, next_cursor } =
            backend.list_threads_page(&listing.query, Some(&cursor));
        read.next_cursor = next_cursor;
        read.threads
            .extend(items.into_iter().filter(|thread| listing.shows(thread)));
        let is_reached = match goal {
            Goal::MoreRows(count) => read.threads.len() >= count,
            Goal::Thread(id) => read.threads.iter().any(|thread| thread.id == id),
        };
        if is_reached {
            break;
        }
    }
    read
}

impl PigeonWorkspace {
    /// Reads the list again. Its first page is ready on return, except for a search, which has to
    /// look through all mail. Rows of later pages stay and are checked in the background.
    pub(crate) fn reload_threads(&mut self, cx: &mut Context<Self>) {
        let listing = self.mail.listing();
        if !listing.is_search() {
            let page = self.backend.list_threads_page(&listing.query, None);
            self.show_first_page(listing, page, cx);
            return;
        }
        let (backend, searched) = (self.backend.clone(), listing.clone());
        let search = cx
            .background_executor()
            .spawn(async move { backend.list_threads_page(&searched.query, None) });
        self.mail.pages.loading = Some(cx.spawn(async move |this, cx| {
            let page = search.await;
            this.update(cx, |this, cx| {
                this.show_first_page(listing, page, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn show_first_page(&mut self, listing: Listing, page: ThreadListPage, cx: &mut Context<Self>) {
        let ThreadListPage { items, next_cursor } = page;
        let is_same_list = self.mail.pages.listing == listing;
        let mut threads: Vec<ThreadSummary> = items
            .into_iter()
            .filter(|thread| listing.shows(thread))
            .collect();
        let first_page_ids: HashSet<ThreadId> = threads.iter().map(|thread| thread.id).collect();
        let completing = &self.mail.completing;
        let older: Vec<ThreadSummary> = match &next_cursor {
            Some(cursor) if is_same_list => std::mem::take(&mut self.mail.threads)
                .into_iter()
                .filter(|thread| {
                    !first_page_ids.contains(&thread.id)
                        && !completing.contains_key(&thread.id)
                        && listing.is_after(thread, cursor)
                })
                .collect(),
            _ => Vec::new(),
        };
        let older_count = older.len();
        threads.extend(older);

        let pages = &mut self.mail.pages;
        pages.loading = None;
        pages.next_cursor = next_cursor;
        if !is_same_list {
            pages.revealing = None;
            pages.asked_for_older_at = None;
        }
        pages.listing = listing;
        let goal = match pages.revealing {
            Some(id) if !threads.iter().any(|thread| thread.id == id) => Some(Goal::Thread(id)),
            _ if older_count > 0 => Some(Goal::MoreRows(older_count)),
            _ => None,
        };
        let first_page_len = threads.len() - older_count;
        self.show_threads(threads);
        self.reload_detail(cx);
        if let Some(goal) = goal {
            self.read_from(first_page_len, goal, cx);
        }
    }

    /// Lists `threads`, with the rows that still dissolve in their old places. An account whose
    /// mail was disconnected leaves its messages on this Mac, and they are not listed.
    fn show_threads(&mut self, mut threads: Vec<ThreadSummary>) {
        threads.retain(|thread| {
            let mut accounts = self.mail_accounts.iter();
            accounts.any(|account| account.id == thread.account_id)
        });
        let mut completing: Vec<&CompletingThread> = self.mail.completing.values().collect();
        completing.sort_by_key(|entry| entry.index);
        for entry in completing {
            if threads.iter().all(|thread| thread.id != entry.summary.id) {
                let index = entry.index.min(threads.len());
                threads.insert(index, entry.summary.clone());
            }
        }
        self.mail.threads = threads;
        self.mail.selection.retain_listed(&self.mail.threads);

        let is_kept = self.mail.selected.is_some_and(|id| {
            self.mail.pages.revealing == Some(id)
                || self.mail.threads.iter().any(|thread| thread.id == id)
        });
        if !is_kept {
            let first = self
                .mail
                .threads
                .iter()
                .find(|thread| !self.mail.completing.contains_key(&thread.id))
                .map(|thread| thread.id);
            self.mail.selected = first;
        }
    }

    /// Replaces the rows from `kept_rows` on with what the backend lists there now.
    fn read_from(&mut self, kept_rows: usize, goal: Goal, cx: &mut Context<Self>) {
        let Some(cursor) = self.mail.pages.next_cursor.clone() else {
            return;
        };
        let kept: HashSet<ThreadId> = self
            .mail
            .threads
            .iter()
            .filter(|thread| !self.mail.completing.contains_key(&thread.id))
            .take(kept_rows)
            .map(|thread| thread.id)
            .collect();
        let backend: Arc<dyn MailUiBackend> = self.backend.clone();
        let listing = self.mail.pages.listing.clone();
        let read = cx
            .background_executor()
            .spawn(async move { read_pages(backend.as_ref(), &listing, cursor, goal) });
        self.mail.pages.loading = Some(cx.spawn(async move |this, cx| {
            let read = read.await;
            this.update(cx, |this, cx| this.show_later_pages(&kept, read, cx))
                .ok();
        }));
    }

    fn show_later_pages(
        &mut self,
        kept: &HashSet<ThreadId>,
        read: ReadPages,
        cx: &mut Context<Self>,
    ) {
        self.mail.pages.loading = None;
        self.mail.pages.next_cursor = read.next_cursor;
        let mut threads: Vec<ThreadSummary> = std::mem::take(&mut self.mail.threads)
            .into_iter()
            .filter(|thread| kept.contains(&thread.id))
            .collect();
        threads.extend(
            read.threads
                .into_iter()
                .filter(|thread| !kept.contains(&thread.id)),
        );
        let revealed = self.mail.pages.revealing.take();
        let selected = self.mail.selected;
        self.show_threads(threads);
        if self.mail.selected != selected {
            self.reload_detail(cx);
        }
        if revealed.is_some() && self.mail.selected == revealed {
            self.scroll_to_selected();
        }
        cx.notify();
    }

    /// Reads the next page when the last rows come into view. After the last page, the servers are
    /// asked for older mail once for every length of the list.
    pub(crate) fn load_more_near(&mut self, last_visible: usize, cx: &mut Context<Self>) {
        let rows = self.mail.threads.len();
        let pages = &mut self.mail.pages;
        if pages.loading.is_some() || last_visible + PREFETCH_ROWS < rows {
            return;
        }
        if pages.next_cursor.is_some() {
            self.read_from(rows, Goal::MoreRows(MIN_NEW_ROWS), cx);
            return;
        }
        let is_at_end = last_visible >= rows;
        if is_at_end && !pages.listing.is_search() && pages.asked_for_older_at != Some(rows) {
            pages.asked_for_older_at = Some(rows);
            let (backend, query) = (self.backend.clone(), pages.listing.query.clone());
            cx.background_executor()
                .spawn(async move { backend.load_older_mail(&query) })
                .detach();
        }
    }

    /// Opens a thread of the current list, also when it is further down than the list is loaded.
    pub(crate) fn reveal_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.mail.selected = Some(thread_id);
        let is_listed = self
            .mail
            .threads
            .iter()
            .any(|thread| thread.id == thread_id);
        if !is_listed && self.mail.pages.next_cursor.is_some() {
            self.mail.pages.revealing = Some(thread_id);
            let rows = self.mail.threads.len();
            self.read_from(rows, Goal::Thread(thread_id), cx);
        }
        self.reload_detail(cx);
        let is_unread = self
            .mail
            .detail
            .as_ref()
            .is_some_and(|detail| detail.summary.unread_count > 0);
        if is_unread && self.backend.set_thread_unread(thread_id, false).is_ok() {
            self.reload_threads(cx);
        }
        self.scroll_to_selected();
        cx.notify();
    }
}
