//! Replay plans and schedule the migrations a backend needs to apply.

use crate::{DbError, EvolveChecked, Migration, Plan, Schema, Upgrade};

fn latest(plan: &Plan) -> u32 {
    u32::try_from(plan.migrations.len()).unwrap_or(u32::MAX)
}

fn versions(backend: &impl EvolveChecked, plans: &[Plan]) -> Result<Vec<u32>, DbError> {
    Schema::latest_plans(plans)?;
    plans
        .iter()
        .map(|plan| {
            let found = backend.version(plan.name)?;
            let known = latest(plan);
            if found > known {
                return Err(DbError::Newer {
                    set: plan.name,
                    found,
                    known,
                });
            }
            Ok(found)
        })
        .collect()
}

fn upgrades(plans: &[Plan], versions: &[u32]) -> Vec<Upgrade> {
    plans
        .iter()
        .zip(versions)
        .filter_map(|(plan, &from)| {
            let to = latest(plan);
            (from < to).then_some(Upgrade {
                set: plan.name,
                from,
                to,
            })
        })
        .collect()
}

impl Schema {
    /// The schema after every migration in the plans, in the order given.
    pub fn latest_plans(plans: &[Plan]) -> Result<Self, DbError> {
        for (i, plan) in plans.iter().enumerate() {
            if plans[..i].iter().any(|other| other.name == plan.name) {
                return Err(DbError::Schema(format!("two sets are named {}", plan.name)));
            }
        }
        let versions: Vec<_> = plans.iter().map(latest).collect();
        schema_at(plans, &versions)
    }
}

fn schema_at(plans: &[Plan], versions: &[u32]) -> Result<Schema, DbError> {
    let mut schema = Schema::default();
    for (plan, &version) in plans.iter().zip(versions) {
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

/// Work out pending upgrades using the backend's recorded versions.
pub fn pending_plans(
    backend: &impl EvolveChecked,
    plans: &[Plan],
) -> Result<Vec<Upgrade>, DbError> {
    Ok(upgrades(plans, &versions(backend, plans)?))
}

/// Replay and validate the proposed schemas, then have the backend apply
/// the pending migrations in order, each in its own transaction.
pub fn migrate_plans(
    backend: &impl EvolveChecked,
    plans: &[Plan],
) -> Result<Vec<Upgrade>, DbError> {
    let mut versions = versions(backend, plans)?;
    let upgrades = upgrades(plans, &versions);
    let mut before = schema_at(plans, &versions)?;
    for (i, plan) in plans.iter().enumerate() {
        for version in versions[i]..latest(plan) {
            let version = version + 1;
            versions[i] = version;
            let after = schema_at(plans, &versions)?;
            match &plan.migrations[version as usize - 1] {
                Migration::Ordinary(steps) => {
                    backend.apply(plan.name, version, &before, &after, steps)?
                }
                Migration::Checked(migration) => {
                    backend.apply_checked(plan.name, version, &before, &after, migration)?
                }
            }
            before = after;
        }
    }
    Ok(upgrades)
}
