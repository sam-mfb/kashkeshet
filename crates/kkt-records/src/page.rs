use super::*;
use std::future::Future;
use std::pin::Pin;

pub type Result<T> = std::result::Result<T, RuleError>;

/// What an operation gives back: a future of its result. Boxed, so the
/// traits work through `dyn`.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// One page of a list, plus the cursor for the next page if there is one.
#[derive(Clone, Debug, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}
