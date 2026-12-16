//! Org and user records and their versioned announcements.

use super::{Reader, StoreError, StoreResult, Writer};
use kkt_api_agent::{OrgAnnouncement, OrgId, SwarmId, UserAnnouncement, UserId};
use kkt_db::{Condition, Insert, Row, Select, Sort, Value, col};

fn equal(column: &'static str, value: impl Into<Value>) -> Condition {
    Condition::Eq(col(column), value.into())
}

fn announcement_versions(table: &'static str, subject: &'static str, id: &str) -> Select {
    Select::columns(table, &["version", "text", "saved_at", "run_id"])
        .filter(equal(subject, id))
        .order(Sort::desc(col("version")))
}

impl Reader<'_> {
    pub(crate) fn org_exists(&self, org: &OrgId) -> StoreResult<bool> {
        Ok(self
            .0
            .first(&Select::columns("orgs", &["id"]).filter(equal("id", org.as_str())))?
            .is_some())
    }

    pub(crate) fn swarm_org(&self, swarm: &SwarmId) -> StoreResult<Option<OrgId>> {
        let row = self
            .0
            .first(&Select::columns("swarms", &["org"]).filter(equal("id", swarm.as_str())))?;
        row.map(|row| row.get::<String>(0).map(OrgId::new))
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) fn user_org(&self, user: &UserId) -> StoreResult<Option<OrgId>> {
        let row = self
            .0
            .first(&Select::columns("users", &["org"]).filter(equal("id", user.as_str())))?;
        row.map(|row| row.get::<String>(0).map(OrgId::new))
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) fn org_announcements(&self, org: &OrgId) -> StoreResult<Vec<OrgAnnouncement>> {
        self.0
            .select(&announcement_versions(
                "org_announcements",
                "org",
                org.as_str(),
            ))?
            .iter()
            .map(|row| org_announcement(org, row))
            .collect()
    }

    pub(crate) fn current_org_announcement(
        &self,
        org: &OrgId,
    ) -> StoreResult<Option<OrgAnnouncement>> {
        self.0
            .first(&announcement_versions(
                "org_announcements",
                "org",
                org.as_str(),
            ))?
            .as_ref()
            .map(|row| org_announcement(org, row))
            .transpose()
    }

    pub(crate) fn current_user_announcement(
        &self,
        user: &UserId,
    ) -> StoreResult<Option<UserAnnouncement>> {
        self.0
            .first(&announcement_versions(
                "user_announcements",
                "user",
                user.as_str(),
            ))?
            .as_ref()
            .map(|row| user_announcement(user, row))
            .transpose()
    }
}

fn org_announcement(org: &OrgId, row: &Row) -> StoreResult<OrgAnnouncement> {
    Ok(OrgAnnouncement {
        org: org.clone(),
        version: row.get(0)?,
        text: row.get(1)?,
        saved_at: row.get(2)?,
        run_id: row.get(3)?,
    })
}

fn user_announcement(user: &UserId, row: &Row) -> StoreResult<UserAnnouncement> {
    Ok(UserAnnouncement {
        user: user.clone(),
        version: row.get(0)?,
        text: row.get(1)?,
        saved_at: row.get(2)?,
        run_id: row.get(3)?,
    })
}

fn created(table: &'static str, id: &str, at: &str, run_id: i64) -> Insert {
    Insert::new(table)
        .value("id", id)
        .value("created_at", at)
        .value("run_id", run_id)
}

impl Writer<'_> {
    pub(crate) fn insert_org(&self, org: &OrgId, at: &str, run_id: i64) -> StoreResult<bool> {
        Ok(self
            .0
            .insert_unless_present(&created("orgs", org.as_str(), at, run_id))?)
    }

    pub(crate) fn insert_user(
        &self,
        org: &OrgId,
        user: &UserId,
        at: &str,
        run_id: i64,
    ) -> StoreResult<bool> {
        Ok(self.0.insert_unless_present(
            &created("users", user.as_str(), at, run_id).value("org", org.as_str()),
        )?)
    }

    pub(crate) fn append_org_announcement(
        &self,
        org: OrgId,
        text: String,
        at: &str,
        run_id: i64,
    ) -> StoreResult<OrgAnnouncement> {
        let version =
            self.append_announcement("org_announcements", "org", org.as_str(), &text, at, run_id)?;
        Ok(OrgAnnouncement {
            org,
            version,
            text,
            saved_at: at.into(),
            run_id,
        })
    }

    pub(crate) fn append_user_announcement(
        &self,
        user: UserId,
        text: String,
        at: &str,
        run_id: i64,
    ) -> StoreResult<UserAnnouncement> {
        let version = self.append_announcement(
            "user_announcements",
            "user",
            user.as_str(),
            &text,
            at,
            run_id,
        )?;
        Ok(UserAnnouncement {
            user,
            version,
            text,
            saved_at: at.into(),
            run_id,
        })
    }

    fn append_announcement(
        &self,
        table: &'static str,
        subject: &'static str,
        id: &str,
        text: &str,
        at: &str,
        run_id: i64,
    ) -> StoreResult<i64> {
        let current = self.0.first(&announcement_versions(table, subject, id))?;
        let version = match current {
            Some(row) => row.get::<i64>(0)?.checked_add(1).ok_or_else(|| {
                StoreError::Database(format!("{table} has exhausted its versions"))
            })?,
            None => 1,
        };
        self.0.insert(
            &Insert::new(table)
                .value(subject, id)
                .value("version", version)
                .value("text", text)
                .value("saved_at", at)
                .value("run_id", run_id),
        )?;
        Ok(version)
    }
}
