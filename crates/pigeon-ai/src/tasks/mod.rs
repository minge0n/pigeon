pub mod calendar_extraction;
pub mod compose_assist;
pub mod search_query;
pub mod thread_brief;

pub use calendar_extraction::{
    CalendarExtractionInput, ExtractedCalendarDraft, build_calendar_extraction_request,
    calendar_extraction_schema, extract_event_from_email, validate_calendar_draft,
};
pub use compose_assist::{
    ComposeDraft, DraftReplyInput, DraftReplyThreadMessage, FreeCalendarSlot,
    RewriteSelectionInput, RewriteTransform, RewrittenText, build_draft_reply_request,
    build_rewrite_selection_request, compose_draft_schema, draft_reply, normalize_nfc,
    rewrite_selection, stream_draft_reply, stream_rewrite_selection,
};
pub use search_query::{
    CompiledMailSearch, NaturalSearchInput, build_natural_search_request, compile_natural_search,
    natural_search_schema, normalize_compiled_search,
};
pub use thread_brief::{
    CitedBullet, MAX_THREAD_BRIEF_MESSAGE_BODY_CHARS, MAX_THREAD_BRIEF_MESSAGES,
    MAX_THREAD_BRIEF_TOTAL_CHARS, ThreadBriefInput, ThreadBriefMessage, ThreadCatchUpBrief,
    build_thread_brief_request, sanitize_thread_brief, summarize_thread, thread_brief_schema,
};
