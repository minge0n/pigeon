#![forbid(unsafe_code)]

pub mod app_identity;
pub mod attachment_text;
pub mod dotenv;
pub mod email_ast;
pub mod error;
pub mod ical;
pub mod itip;
pub mod jwz;
pub mod markdown_mime;
pub mod mime;
pub mod model;
pub mod recurrence;
pub mod text_buffer;
mod vtimezone;

pub use error::PimCoreError;
