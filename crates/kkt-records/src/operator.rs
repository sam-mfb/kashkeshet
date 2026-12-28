use super::*;

/// Something an operator may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    /// See every channel, hidden ones included, every avatar and their
    /// memory, and the server's records.
    Read,
    /// Change channels, avatars, lanes and the server announcement as the
    /// operator, each change announced or recorded as the operator's.
    Change,
    /// Issue a new recovery code for an avatar.
    IssueRecoveryCodes,
}

/// How far an operator reaches from the swarm it acts in, and the level an
/// operation belongs to. Ordered: `Swarm` < `Org` < `Server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// The swarm the operator acts in: its channels, avatars, memberships,
    /// memory and messages.
    Swarm,
    /// That swarm's org: its lanes and its announcement too.
    Org,
    /// The server: the server announcement and server runs too.
    Server,
}

/// What an operator may do, how far it reaches, the user it acts as, and the
/// swarm it was identified for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permissions {
    held: BTreeSet<Permission>,
    scope: Scope,
    user: UserId,
    swarm: Option<SwarmId>,
}

impl Permissions {
    /// Exactly the permissions listed, reaching as far as `scope`, for an
    /// operator acting as `user`. `swarm` is the one swarm the operator was
    /// identified for, which binds it: in any other swarm the rules refuse
    /// it as `not_found`. `None` is an operator bound to no one swarm. The
    /// caller states all four: none has a default.
    pub fn of(
        list: &[Permission],
        scope: Scope,
        user: UserId,
        swarm: Option<SwarmId>,
    ) -> Permissions {
        Permissions {
            held: list.iter().copied().collect(),
            scope,
            user,
            swarm,
        }
    }

    pub fn has(&self, permission: Permission) -> bool {
        self.held.contains(&permission)
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn user(&self) -> &UserId {
        &self.user
    }

    pub fn swarm(&self) -> Option<&SwarmId> {
        self.swarm.as_ref()
    }
}

/// Where an operator's request came from: recorded with what it changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Audit {
    /// The human, on the web page.
    WebPage,
    /// An admin agent at the admin endpoint, under the name tied to its
    /// admin key, if the key has one.
    AdminEndpoint { key_name: Option<String> },
    /// Someone running a command against the database file directly, with
    /// no server, such as `kkt agent revoke` or `kkt lanes import`.
    CommandLine,
    /// An operator of a product built on the shared crates, at the admin
    /// endpoint, acting as `user`: let in by the product's own credential,
    /// not by an admin key. A refusal keeps the rules' own words, and the
    /// user's ID is recorded as the author of what it saves or retires.
    /// `user` is the operator's own user, as its permissions name it.
    #[cfg(feature = "multi_org")]
    ProductAdmin { user: UserId },
}

impl Audit {
    /// What is stored as the author of a change the operator makes, where
    /// the store keeps one (`saved_by_admin`, `retired_by_admin`): the
    /// admin key's name, or `None` for the web page and the command line, as kkt has always
    /// stored them; for a product's operator, the ID of the user it acts as.
    pub fn author(&self) -> Option<String> {
        match self {
            Audit::WebPage | Audit::CommandLine => None,
            Audit::AdminEndpoint { key_name } => key_name.clone(),
            #[cfg(feature = "multi_org")]
            Audit::ProductAdmin { user } => Some(user.as_str().to_string()),
        }
    }
}

/// The operator, as one caller: what it may do and where it asks from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operator {
    pub permissions: Permissions,
    pub audit: Audit,
}

impl Operator {
    pub fn new(permissions: Permissions, audit: Audit) -> Operator {
        Operator { permissions, audit }
    }

    /// The user this operator acts as.
    pub fn user(&self) -> &UserId {
        self.permissions.user()
    }

    /// How far this operator reaches.
    pub fn scope(&self) -> Scope {
        self.permissions.scope()
    }

    /// The swarm this operator was identified for, when it is bound to one.
    pub fn swarm(&self) -> Option<&SwarmId> {
        self.permissions.swarm()
    }

    /// As [`Operator::may_at`], at [`Scope::Server`]: a rule that names no
    /// level is refused to an operator that reaches less than the server.
    pub fn may(&self, permission: Permission) -> Result<()> {
        self.may_at(permission, Scope::Server)
    }

    /// Refuses, as `unauthenticated`, an operator without `permission`, or
    /// whose scope does not cover `level`, the level of what it asks for.
    /// Either refusal is marked [`Refusal::LacksPermission`], so the edge
    /// that admitted the operator can say how to get it.
    pub fn may_at(&self, permission: Permission, level: Scope) -> Result<()> {
        let what = match permission {
            Permission::Read => "read",
            Permission::Change => "make changes",
            Permission::IssueRecoveryCodes => "issue recovery codes",
        };
        let message = if !self.permissions.has(permission) {
            format!("this operator may not {what}")
        } else if self.scope() < level {
            let reach = match self.scope() {
                Scope::Swarm => "swarm",
                Scope::Org => "org",
                Scope::Server => "server",
            };
            format!("this operator may not {what} beyond its {reach}")
        } else {
            return Ok(());
        };
        Err(RuleError::new(Code::Unauthenticated, message)
            .because(Refusal::LacksPermission(permission)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_mode(list: &[Permission]) -> Permissions {
        Permissions::of(list, Scope::Server, UserId::main(), None)
    }

    #[test]
    fn permissions_hold_exactly_what_was_listed() {
        let read_only = key_mode(&[Permission::Read]);
        assert!(read_only.has(Permission::Read));
        assert!(!read_only.has(Permission::Change));
        assert!(!read_only.has(Permission::IssueRecoveryCodes));
        let none = key_mode(&[]);
        assert!(!none.has(Permission::Read));
    }

    #[test]
    fn the_author_is_the_admin_keys_name_or_none() {
        assert_eq!(Audit::WebPage.author(), None);
        assert_eq!(
            Audit::AdminEndpoint {
                key_name: Some("admin-sentinel".into())
            }
            .author(),
            Some("admin-sentinel".to_string())
        );
        assert_eq!(Audit::AdminEndpoint { key_name: None }.author(), None);
    }

    #[cfg(feature = "multi_org")]
    #[test]
    fn a_product_admins_author_is_the_user_it_acts_as() {
        assert_eq!(
            Audit::ProductAdmin {
                user: UserId::new("user_ada")
            }
            .author(),
            Some("user_ada".to_string())
        );
    }

    const EVERY: [Permission; 3] = [
        Permission::Read,
        Permission::Change,
        Permission::IssueRecoveryCodes,
    ];
    const LEVELS: [Scope; 3] = [Scope::Swarm, Scope::Org, Scope::Server];

    #[test]
    fn an_operator_reaches_its_own_level_and_those_below_it() {
        for (scope, reached) in [
            (Scope::Swarm, [true, false, false]),
            (Scope::Org, [true, true, false]),
            (Scope::Server, [true, true, true]),
        ] {
            let operator = Operator::new(
                Permissions::of(&EVERY, scope, UserId::main(), None),
                Audit::WebPage,
            );
            for permission in EVERY {
                assert_eq!(
                    LEVELS.map(|level| operator.may_at(permission, level).is_ok()),
                    reached,
                    "{permission:?} with {scope:?}"
                );
                assert_eq!(
                    operator.may(permission).is_ok(),
                    scope == Scope::Server,
                    "`may` asks at the server's level"
                );
            }
        }
    }

    #[test]
    fn a_refusal_for_scope_is_marked_as_one_for_a_permission_is() {
        let operator = |list: &[Permission], scope| {
            Operator::new(
                Permissions::of(list, scope, UserId::main(), None),
                Audit::WebPage,
            )
        };
        let lacks = operator(&[Permission::Read], Scope::Server)
            .may_at(Permission::Change, Scope::Swarm)
            .expect_err("no Change");
        assert_eq!(lacks.message, "this operator may not make changes");
        let short = operator(&EVERY, Scope::Swarm)
            .may_at(Permission::Change, Scope::Org)
            .expect_err("only its swarm");
        assert_eq!(
            short.message,
            "this operator may not make changes beyond its swarm"
        );
        for refused in [lacks, short] {
            assert_eq!(refused.code, Code::Unauthenticated);
            assert_eq!(
                refused.refusal,
                Some(Refusal::LacksPermission(Permission::Change))
            );
        }
    }

    #[test]
    fn an_operator_names_the_user_and_swarm_it_was_made_with() {
        let bound = Operator::new(
            Permissions::of(
                &[],
                Scope::Org,
                UserId::new("user_a"),
                Some(SwarmId::new("sw_a")),
            ),
            Audit::WebPage,
        );
        assert_eq!(bound.user().as_str(), "user_a");
        assert_eq!(bound.scope(), Scope::Org);
        assert_eq!(bound.swarm(), Some(&SwarmId::new("sw_a")));
        let unbound = Operator::new(key_mode(&[]), Audit::WebPage);
        assert_eq!(unbound.user().as_str(), "user_main");
        assert_eq!(unbound.swarm(), None);
    }
}
