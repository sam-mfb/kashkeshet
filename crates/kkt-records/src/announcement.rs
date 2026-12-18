use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ServerAnnouncement {
    pub version: i64,
    pub text: String,
    pub saved_at: String,
    pub run_id: i64,
    /// The admin agent that saved this version, acting as the operator,
    /// such as `admin-sentinel`; `None` when the human operator saved it.
    pub saved_by_admin: Option<String>,
}

/// One version of an org's announcement, shown to every avatar in the org.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OrgAnnouncement {
    pub org: OrgId,
    pub version: i64,
    pub text: String,
    pub saved_at: String,
    pub run_id: i64,
}

/// One version of a user's announcement, shown to the avatars it owns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UserAnnouncement {
    pub user: UserId,
    pub version: i64,
    pub text: String,
    pub saved_at: String,
    pub run_id: i64,
}

/// The announcements beyond the server's that apply to a reply. Key mode has
/// neither.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyAnnouncements {
    pub org: Option<OrgAnnouncement>,
    pub user: Option<UserAnnouncement>,
}
