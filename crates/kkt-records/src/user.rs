use super::*;

/// The ID of [`UserId::main`].
const MAIN: &str = "user_main";

/// A user, as an opaque ID: it owns avatars, and is who an operator acts as.
/// Every user is in exactly one org. It says nothing of the person: no name,
/// email, role or sign-in.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct UserId(String);

impl UserId {
    /// The user with this ID.
    pub fn new(id: impl Into<String>) -> UserId {
        UserId(id.into())
    }

    /// `user_main`, key mode's one user.
    pub fn main() -> UserId {
        UserId::new(MAIN)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
