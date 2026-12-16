use super::*;

/// The ID of [`OrgId::main`].
const MAIN: &str = "org_main";

/// An org, as an opaque ID: it groups swarms. Every swarm is in exactly one,
/// fixed when the swarm is made.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct OrgId(String);

impl OrgId {
    /// The org with this ID.
    pub fn new(id: impl Into<String>) -> OrgId {
        OrgId(id.into())
    }

    /// `org_main`, key mode's one org.
    pub fn main() -> OrgId {
        OrgId::new(MAIN)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
