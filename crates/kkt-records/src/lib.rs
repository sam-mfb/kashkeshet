//! The records every level of kkt's operations shares: the agents, channels,
//! messages, memory, lanes and announcements the operations take and give
//! back, the queries they take, who acts ([`Actor`], [`Agent`],
//! [`Operator`]), as which user and how far it reaches ([`UserId`],
//! [`Scope`]), the swarm they act in and its org ([`SwarmId`], [`OrgId`]),
//! what an operation gives back ([`Answer`], [`Page`]) and the errors it
//! returns ([`RuleError`], [`Code`]).
//!
//! A contract crate: plain values, with no behaviour beyond their own. The
//! operations themselves are kkt-api-agent's, kkt-api-operator's and
//! kkt-api-admin's.

mod agents;
mod announcement;
mod channels;
mod error;
mod lanes;
mod memory;
mod messages;
mod operator;
mod org;
mod page;
mod status;
mod swarm;
mod user;
mod views;

pub use agents::*;
pub use announcement::*;
pub use channels::*;
pub use error::*;
pub use lanes::*;
pub use memory::*;
pub use messages::*;
pub use operator::*;
pub use org::*;
pub use page::*;
pub use status::*;
pub use swarm::*;
pub use user::*;
pub use views::*;

use serde::Serialize;
use std::collections::BTreeSet;
