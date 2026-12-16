//! Replay plan declarations at recorded versions and schedule upgrades.

use crate::{DbError, Migration, Plan, Schema, Upgrade};

fn latest(plan: &Plan) -> u32 {
    u32::try_from(plan.migrations.len()).unwrap_or(u32::MAX)
}

fn unique_names(plans: impl IntoIterator<Item = &'static str>) -> Result<(), DbError> {
    let mut seen = std::collections::HashSet::new();
    for name in plans {
        if !seen.insert(name) {
            return Err(DbError::Schema(format!("two sets are named {name}")));
        }
    }
    Ok(())
}

impl Schema {
    /// The schema after every migration in the plans, in the order given.
    pub fn latest_plans(plans: &[Plan]) -> Result<Self, DbError> {
        unique_names(plans.iter().map(|plan| plan.name))?;
        let versions: Vec<_> = plans.iter().map(|plan| (plan, latest(plan))).collect();
        schema_at(&versions)
    }
}

fn schema_at(versions: &[(&Plan, u32)]) -> Result<Schema, DbError> {
    let mut schema = Schema::default();
    for &(plan, version) in versions {
        for migration in plan.migrations.iter().take(version as usize) {
            match migration {
                Migration::Ordinary(steps) => {
                    for step in steps {
                        step.apply_to(&mut schema)?;
                    }
                    schema.check_references()?;
                }
                Migration::Checked(migration) => {
                    schema = migration.prepare(&schema)?.into_after();
                }
            }
        }
    }
    Ok(schema)
}

/// Work out pending upgrades from the plan declarations and the database's
/// recorded versions, in plan order.
pub fn pending_plans(versions: &[(&Plan, u32)]) -> Result<Vec<Upgrade>, DbError> {
    unique_names(versions.iter().map(|(plan, _)| plan.name))?;
    let mut upgrades = Vec::new();
    let mut target = Vec::new();
    for &(plan, from) in versions {
        let to = latest(plan);
        if from > to {
            return Err(DbError::Newer {
                set: plan.name,
                found: from,
                known: to,
            });
        }
        if from < to {
            upgrades.push(Upgrade {
                set: plan.name,
                from,
                to,
            });
        }
        target.push((plan, to));
    }
    schema_at(&target)?;
    Ok(upgrades)
}

/// One transition for a backend to apply as a transaction.
pub struct PlannedMigration<'a> {
    pub set: &'static str,
    pub version: u32,
    pub before: Schema,
    pub after: Schema,
    pub migration: &'a Migration,
}

/// Validate a migration schedule and calculate the schemas each migration
/// will see. The backend applies these transactions in order.
pub fn plan_migrations<'a>(
    versions: &[(&'a Plan, u32)],
) -> Result<(Vec<Upgrade>, Vec<PlannedMigration<'a>>), DbError> {
    let upgrades = pending_plans(versions)?;
    let mut applied_versions = versions.to_vec();
    let mut before = schema_at(&applied_versions)?;
    let mut migrations = Vec::new();
    for (i, &(plan, from)) in versions.iter().enumerate() {
        for applied in from..latest(plan) {
            let version = applied + 1;
            applied_versions[i].1 = version;
            let after = schema_at(&applied_versions)?;
            migrations.push(PlannedMigration {
                set: plan.name,
                version,
                before,
                after: after.clone(),
                migration: &plan.migrations[applied as usize],
            });
            before = after;
        }
    }
    Ok((upgrades, migrations))
}
