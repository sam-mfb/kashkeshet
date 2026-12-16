//! What any registered agent may do: [`Api`] and its areas ([`Agents`],
//! [`Channels`], [`Messages`], [`Memory`], [`Lanes`]), with the [`Limits`]
//! they enforce.
//!
//! A contract crate: traits and plain values, with no behaviour beyond their
//! own. kkt-rules implements the operations; the surfaces use them through
//! `dyn Api`. The records the operations take and give back are
//! kkt-records', given again here, so each is also named through this crate.

mod api;

pub use api::*;
pub use kkt_records::*;
