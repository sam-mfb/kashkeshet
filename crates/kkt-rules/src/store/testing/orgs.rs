//! Two orgs stay apart in a store, on any backend.
//!
//! The org of the main swarm is asked everything: every read in one of its
//! swarms, and every read of what an org holds. Then a second org is seeded
//! with avatars of the same handles and a lane of the same name, and asked
//! the same: every answer must be as it was, and the second org's own must
//! show nothing of the first. Changes made in the second org, aimed at the
//! first, must change nothing. Last, rows that would tie one org to another
//! are written past the store, straight to the database: it must refuse
//! each one itself.

use super::*;
use kkt_db::{Condition, ConstraintKind, DbError, Insert, Select, Sort, Update, col};

const LANE: &str = "shared-lane";
/// A handle only the second org has.
const ONLY_FAR: &str = "far-only";

fn far_org() -> OrgId {
    OrgId::new("org_far")
}

fn far_swarm() -> SwarmId {
    SwarmId::new("sw_far")
}

fn far_user() -> UserId {
    UserId::new("user_far")
}

/// Every read of what `org` holds, as seen from `swarm`, and of whether a
/// handle is taken there.
fn org_reads(
    store: &Reader<'_>,
    org: &OrgId,
    swarm: &SwarmId,
    ids: &AllIds,
) -> StoreResult<String> {
    let mut out = format!(
        "org_of = {:?}\nlanes = {:?}\nlanes_after = {:?}\ntakeable = {:?}\n\
         lane = {:?}\nhistory = {:?}\nversion = {:?}\nannouncement = {:?}\n",
        store.org_of(swarm)?,
        store.lanes(org)?,
        store.lanes_after(org, None, 100)?,
        store.takeable_lanes_after(org, None, 100)?,
        store.lane(org, LANE)?,
        store.lane_history(org, LANE)?,
        store.lane_version(org, LANE, 1)?,
        store.current_org_announcement(org)?,
    );
    #[cfg(feature = "multi_org")]
    out.push_str(&format!(
        "announcements = {:?}\n",
        store.org_announcements(org)?
    ));
    for agent in ids.agents.iter().map(String::as_str).chain([ONLY_FAR]) {
        let taken = store.agent_name_taken(swarm, agent)?;
        out.push_str(&format!("{agent} taken = {taken}\n"));
    }
    Ok(out)
}

/// Adds the second org, its user, its swarm, its lane and announcement, and
/// rows of every sort, with the first org's handles.
fn seed_far(store: &Writer<'_>, run_id: i64) -> StoreResult<Seeded> {
    let (org, swarm, user) = (far_org(), far_swarm(), far_user());
    let made = |table, id: &str| {
        Insert::new(table)
            .value("id", id)
            .value("created_at", AT)
            .value("run_id", run_id)
    };
    store.0.insert(&made("orgs", org.as_str()))?;
    store
        .0
        .insert(&made("users", user.as_str()).value("org", org.as_str()))?;
    store.insert_swarm(&org, &swarm, AT, run_id)?;
    store.0.insert(
        &Insert::new("org_announcements")
            .value("org", org.as_str())
            .value("version", 1_i64)
            .value("text", "far announcement")
            .value("saved_at", AT)
            .value("run_id", run_id),
    )?;
    store.insert_lane(&org, LANE, AT, run_id)?;
    store.append_lane_version(
        &org,
        &NewLaneVersionRecord {
            lane: LANE.into(),
            description: "A far lane".into(),
            text: "Do the far work.".into(),
            saved_at: AT.into(),
            run_id,
            saved_by_admin: None,
            source: None,
        },
    )?;
    store.insert_agent(
        &swarm,
        &user,
        &NewAgentRecord {
            name: ONLY_FAR.into(),
            token_hash: None,
            recovery_hash: None,
            created_at: AT.into(),
            last_seen: None,
            run_id,
        },
    )?;
    let far = Owned {
        swarm: &swarm,
        owner: &user,
        handles: "home",
    };
    seed_for(store, far, "far", run_id)
}

/// Checks that two orgs stay apart in `db`, which [`super::swarms_stay_apart`]
/// has been through: `home` and `away` are its swarms, in the main org.
pub(super) async fn orgs_stay_apart(
    db: &Db,
    home: Seeded,
    away: Seeded,
    run_id: i64,
) -> Result<(), String> {
    let ties = db
        .write(move |w| Ok::<_, StoreError>(reads_and_changes(w, &home, &away, run_id)))
        .await
        .map_err(|e| e.to_string())??;
    for (what, change) in ties.changes() {
        let refused = db
            .write(move |w| {
                let before = tied_rows(w.0)?;
                match change(w.0) {
                    Err(DbError::Constraint {
                        kind: ConstraintKind::Reference,
                        ..
                    }) => {}
                    Err(other) => return Ok(Some(format!("failed, but as {other:?}"))),
                    Ok(()) => return Ok(Some("was taken by the database".into())),
                }
                // In the same write, so before anything is rolled back.
                let left = tied_rows(w.0)? != before;
                Ok::<_, StoreError>(left.then(|| "was refused, but left something".into()))
            })
            .await
            .map_err(|e| format!("{what}: {e}"))?;
        if let Some(other) = refused {
            return Err(format!("{what} {other}"));
        }
    }
    Ok(())
}

/// What the changes in [`Ties::changes`] would add to or alter.
fn tied_rows(c: &kkt_db::Connection<'_>) -> Result<Vec<Vec<kkt_db::Value>>, DbError> {
    let mut rows = Vec::new();
    for (table, columns) in [
        ("agents_v2", &["id", "lane_id"][..]),
        ("channels_v2", &["id", "owner", "note_edited_by"]),
        ("messages_v2", &["id"]),
        ("change_log", &["id"]),
    ] {
        let select = Select::columns(table, columns).order(Sort::asc(col("id")));
        rows.extend(c.select(&select)?.into_iter().map(|row| row.into_values()));
    }
    Ok(rows)
}

fn reads_and_changes(
    store: &Writer<'_>,
    home: &Seeded,
    away: &Seeded,
    run_id: i64,
) -> Result<Ties, String> {
    let fail = |e: StoreError| e.to_string();
    let mut ids = AllIds::default();
    ids.add(home);
    ids.add(away);
    ids.channels.extend(channel_ids("far"));
    let near = |store: &Reader<'_>| -> StoreResult<String> {
        let mut all = String::new();
        for swarm in [&home.swarm, &away.swarm] {
            all += &every_read(store, swarm, &ids)?;
            all += &org_reads(store, &OrgId::main(), swarm, &ids)?;
        }
        Ok(all)
    };

    let before = near(store).map_err(fail)?;
    let far = seed_far(store, run_id).map_err(fail)?;
    let same = |what: &str, after: &str| match first_difference(&before, after) {
        Some((was, now)) => Err(format!("{what}:\n  before: {was}\n  after:  {now}")),
        None => Ok(()),
    };
    same(
        "a read in one org changed when another org was seeded",
        &near(store).map_err(fail)?,
    )?;

    let mut own = every_read(store, &far.swarm, &ids).map_err(fail)?;
    own += &org_reads(store, &far_org(), &far.swarm, &ids).map_err(fail)?;
    for mark in ["far secret", "far note", "far memory", "Do the far work."] {
        if !own.contains(mark) {
            return Err(format!("the far org's own reads never show {mark:?}"));
        }
    }
    let answers = own.lines().filter_map(|line| line.split_once(" = "));
    for (question, answer) in answers {
        for mark in [
            "home secret",
            "home note",
            "home memory",
            "home describes",
            "ch_home",
            "away",
            "Do the work.",
        ] {
            if answer.contains(mark) {
                return Err(format!("the far org's {question} shows {mark:?}: {answer}"));
            }
        }
    }

    // `away`'s handles are no one's in the far org, so each of these names
    // the other org's rows and nothing else.
    changes_aimed_across(store, &far, away, run_id)?;
    same(
        "a change in one org reached another",
        &near(store).map_err(fail)?,
    )?;

    let id = |swarm: &SwarmId, handle: &str| -> Result<i64, String> {
        let found = store.avatar_owner(swarm, handle).map_err(fail)?;
        found.map(|(id, _)| id).ok_or(format!("no {handle}"))
    };
    let lanes = Select::columns("lanes_v2", &["id"])
        .filter(Condition::Eq(col("org"), far_org().as_str().into()));
    let lane = store.0.first(&lanes).map_err(|e| e.to_string())?;
    Ok(Ties {
        home_agent: id(&home.swarm, &home.agents[0])?,
        far_agent: id(&far.swarm, &far.agents[0])?,
        far_lane: lane
            .ok_or("the far org has no lane")?
            .get(0)
            .map_err(|e| e.to_string())?,
        home_swarm: home.swarm.as_str().into(),
        home_channel: home.channels[0].clone(),
        run_id,
    })
}

/// What the rows that would tie the two orgs name.
struct Ties {
    home_agent: i64,
    far_agent: i64,
    far_lane: i64,
    home_swarm: String,
    home_channel: String,
    run_id: i64,
}

type Change = Box<dyn FnOnce(&kkt_db::Connection<'_>) -> Result<(), DbError> + Send>;

impl Ties {
    /// Each row or change that would tie one org to the other.
    fn changes(&self) -> Vec<(&'static str, Change)> {
        let (main, far) = (OrgId::main(), far_org());
        let insert = |insert: Insert| -> Change { Box::new(move |c| c.insert(&insert).map(drop)) };
        let update = |update: Update| -> Change { Box::new(move |c| c.update(&update).map(drop)) };
        let agent = |name: &str, org: &OrgId, owner: &UserId| {
            Insert::new("agents_v2")
                .value("id", 1_000_000_i64)
                .value("org", org.as_str())
                .value("swarm", self.home_swarm.as_str())
                .value("owner", owner.as_str())
                .value("name", name)
                .value("created_at", AT)
        };
        let channel = |org: &OrgId| {
            Insert::new("channels_v2")
                .value("id", "ch_tie")
                .value("org", org.as_str())
                .value("swarm", self.home_swarm.as_str())
                .value("name", "tie")
                .value("is_open", true)
                .value("created_at", AT)
        };
        let message = |org: &OrgId, swarm: &str| {
            Insert::new("messages_v2")
                .value("org", org.as_str())
                .value("swarm", swarm)
                .value("number", 1_000_000_i64)
                .value("channel_id", self.home_channel.as_str())
                .value("body", "tie")
                .value("created_at", AT)
        };
        let at_channel = || Condition::Eq(col("id"), self.home_channel.as_str().into());
        let at_agent = || Condition::Eq(col("id"), self.home_agent.into());
        vec![
            (
                "an avatar in a swarm of another org",
                insert(agent("tie", &far, &far_user())),
            ),
            (
                "an avatar owned by another org's user",
                insert(agent("tie", &main, &far_user())),
            ),
            (
                "an avatar with another org's lane",
                update(Update::new("agents_v2", at_agent()).set("lane_id", self.far_lane)),
            ),
            ("a channel in a swarm of another org", insert(channel(&far))),
            (
                "a channel made by another org's avatar",
                insert(channel(&main).value("created_by", self.far_agent)),
            ),
            (
                "a channel owned by another org's avatar",
                update(Update::new("channels_v2", at_channel()).set("owner", self.far_agent)),
            ),
            (
                "a note by another org's avatar",
                update(
                    Update::new("channels_v2", at_channel()).set("note_edited_by", self.far_agent),
                ),
            ),
            (
                "a message whose org is not its channel's",
                insert(message(&far, &self.home_swarm)),
            ),
            (
                "a message whose swarm is not its channel's",
                insert(message(&main, far_swarm().as_str())),
            ),
            (
                "a message from another org's avatar",
                insert(message(&main, &self.home_swarm).value("agent_id", self.far_agent)),
            ),
            (
                "a change logged to one org and another's swarm",
                insert(
                    Insert::new("change_log")
                        .value("at", AT)
                        .value("run_id", self.run_id)
                        .value("org", far.as_str())
                        .value("swarm", self.home_swarm.as_str())
                        .value("surface", "test")
                        .value("kind", "tie")
                        .value("subject", "tie"),
                ),
            ),
        ]
    }
}
