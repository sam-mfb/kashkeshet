use super::*;
use kkt_records::{OrgAnnouncement, OrgId, Scope, UserId};

/// The announcement of the org the operator's swarm is in, which every
/// avatar in the org sees.
pub trait OrgAnnouncements: Send + Sync {
    /// Every version of this swarm's org's announcement, newest first.
    /// Needs `Read` at [`Scope::Org`].
    fn org_announcement_history<'a>(
        &'a self,
        operator: &'a Operator,
    ) -> Answer<'a, Vec<OrgAnnouncement>>;

    /// Saves a new version of this swarm's org's announcement; empty text
    /// clears it. Needs `Change` at [`Scope::Org`].
    fn save_org_announcement(&self, actor: Actor, text: String) -> Answer<'_, OrgAnnouncement>;
}

/// One change in the change log, as an admin sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChangeRecord {
    pub at: String,
    /// Who acted; `None` when the server acted on its own.
    pub user: Option<UserId>,
    /// The avatar's handle, when an avatar acted.
    pub avatar: Option<String>,
    /// The org acted on; `None` where the change has none.
    pub org: Option<OrgId>,
    /// The swarm acted on; `None` where the change has none.
    pub swarm: Option<SwarmId>,
    /// Where the change came from, such as the web page or a product's tool.
    pub surface: String,
    pub kind: String,
    /// What changed: an ID, a handle or a lane's name, never text anyone
    /// wrote.
    pub subject: String,
}

/// Who changed what.
pub trait ChangeLog: Send + Sync {
    /// The changes at `level` that are still kept, newest first. At
    /// [`Scope::Swarm`], those in the operator's swarm; at [`Scope::Org`],
    /// those in that swarm's org, its swarms' included; at
    /// [`Scope::Server`], all. Needs `Change` at `level`: the log is for
    /// those who administer, not for every reader.
    fn changes<'a>(
        &'a self,
        operator: &'a Operator,
        level: Scope,
        limit: usize,
        cursor: Option<String>,
    ) -> Answer<'a, Page<ChangeRecord>>;
}
