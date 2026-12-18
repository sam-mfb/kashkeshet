//! Checks that a question or change fits the schema: its tables and
//! columns exist, references are followed only through reference
//! columns, and values are of their columns' types. Every backend runs
//! these first, so a mistake in a store is the same error everywhere.
//! They are [`Schema`]'s methods: which questions and changes are valid is
//! part of the contract every backend honours.

use crate::{
    Assign, ColumnType, Condition, Count, DbError, Delete, Field, Group, Insert, Operand, OrderBy,
    Related, Schema, Select, Sort, Table, Update, Value,
};

fn fail<T>(what: String) -> Result<T, DbError> {
    Err(DbError::Schema(what))
}

/// The type of `operand` read from a row of `table`.
pub(crate) fn operand_type(
    schema: &Schema,
    table: &Table,
    operand: &Operand,
) -> Result<ColumnType, DbError> {
    match operand {
        Operand::Column(name) => Ok(table.require(name)?.ty),
        Operand::Through { reference, column } => {
            let Some(target) = &table.require(reference)?.references else {
                return fail(format!("{}.{reference} is not a reference", table.name));
            };
            let target = schema.require(target.table)?;
            Ok(target.require(column)?.ty)
        }
    }
}

fn same(a: ColumnType, b: ColumnType) -> bool {
    let int = |t| matches!(t, ColumnType::Int | ColumnType::Key);
    a == b || (int(a) && int(b))
}

fn check_value(ty: ColumnType, value: &Value, what: &str) -> Result<(), DbError> {
    if value.is_null() {
        return fail(format!(
            "{what} is compared with null, which is never equal: use IsNull"
        ));
    }
    if !ty.admits(value) {
        return fail(format!("{what} is a {ty:?}, not a {}", value.kind()));
    }
    Ok(())
}

fn related<'s>(schema: &'s Schema, table: &Table, related: &Related) -> Result<&'s Table, DbError> {
    let other = schema.require(related.table)?;
    let theirs = other.require(related.column)?.ty;
    let ours = table.require(related.to)?.ty;
    if !same(theirs, ours) {
        return fail(format!(
            "{}.{} and {}.{} are of different types",
            other.name, related.column, table.name, related.to
        ));
    }
    condition(schema, other, &related.filter)?;
    Ok(other)
}

/// Checks a condition on rows of `table`.
pub(crate) fn condition(
    schema: &Schema,
    table: &Table,
    condition: &Condition,
) -> Result<(), DbError> {
    let typed = |operand: &Operand| operand_type(schema, table, operand);
    let text = |operand: &Operand| match typed(operand)? {
        ColumnType::Text => Ok(()),
        other => fail(format!("{operand:?} is a {other:?}, not text")),
    };
    match condition {
        Condition::True => Ok(()),
        Condition::Eq(o, v)
        | Condition::Ne(o, v)
        | Condition::Lt(o, v)
        | Condition::Le(o, v)
        | Condition::Gt(o, v)
        | Condition::Ge(o, v) => check_value(typed(o)?, v, &format!("{o:?}")),
        Condition::IsNull(o) | Condition::NotNull(o) => typed(o).map(drop),
        Condition::OneOf(o, values) => {
            let ty = typed(o)?;
            values
                .iter()
                .try_for_each(|v| check_value(ty, v, &format!("{o:?}")))
        }
        Condition::In(o, inner) => {
            let ty = typed(o)?;
            select(schema, inner)?;
            let [field] = inner.fields.as_slice() else {
                return fail(format!(
                    "{o:?} is compared with a select of {} fields",
                    inner.fields.len()
                ));
            };
            let other = schema.require(inner.table)?;
            let theirs = match field {
                Field::Value(operand) => operand_type(schema, other, operand)?,
                _ => return fail("a select compared with must return a column".into()),
            };
            if !same(ty, theirs) {
                return fail(format!(
                    "{o:?} is a {ty:?}, and the select returns {theirs:?}"
                ));
            }
            Ok(())
        }
        Condition::EqIgnoringAsciiCase(o, _) | Condition::ContainsIgnoringAsciiCase(o, _) => {
            text(o)
        }
        Condition::Exists(r) => related(schema, table, r).map(drop),
        Condition::All(all) | Condition::Any(all) => all
            .iter()
            .try_for_each(|c| self::condition(schema, table, c)),
        Condition::Not(c) => self::condition(schema, table, c),
    }
}

fn order_type(schema: &Schema, table: &Table, by: &OrderBy) -> Result<ColumnType, DbError> {
    match by {
        OrderBy::Operand(o) => operand_type(schema, table, o),
        OrderBy::FirstOf(a, b) => {
            let (ta, tb) = (
                operand_type(schema, table, a)?,
                operand_type(schema, table, b)?,
            );
            if !same(ta, tb) {
                return fail(format!("{a:?} and {b:?} are of different types"));
            }
            Ok(ta)
        }
    }
}

pub(crate) fn select(schema: &Schema, select: &Select) -> Result<(), DbError> {
    let table = schema.require(select.table)?;
    for field in &select.fields {
        match field {
            Field::Value(o) => {
                operand_type(schema, table, o)?;
            }
            Field::Count(r) | Field::Exists(r) => {
                related(schema, table, r)?;
            }
            Field::Max(r, column) => {
                related(schema, table, r)?.require(column)?;
            }
            Field::Newest {
                related: r,
                by,
                column,
            } => {
                let other = related(schema, table, r)?;
                other.require(by)?;
                other.require(column)?;
            }
        }
    }
    condition(schema, table, &select.filter)?;
    let mut types = Vec::new();
    for sort in &select.order {
        let (Sort::Asc(by) | Sort::Desc(by)) = sort;
        types.push(order_type(schema, table, by)?);
    }
    if let Some(after) = &select.after {
        if after.len() != select.order.len() {
            return fail(format!(
                "`after` has {} values for {} sorts",
                after.len(),
                select.order.len()
            ));
        }
        for (ty, value) in types.iter().zip(after) {
            check_value(*ty, value, "an `after` value")?;
        }
    }
    Ok(())
}

pub(crate) fn search(schema: &Schema, search: &crate::search::Search) -> Result<(), DbError> {
    schema.check_search_select(&search.select)?;
    schema.check_excerpt(search)
}

pub(crate) fn count(schema: &Schema, count: &Count) -> Result<(), DbError> {
    condition(schema, schema.require(count.table)?, &count.filter)
}

pub(crate) fn group(schema: &Schema, group: &Group) -> Result<(), DbError> {
    let table = schema.require(group.table)?;
    operand_type(schema, table, &group.by)?;
    for o in &group.also {
        operand_type(schema, table, o)?;
    }
    table.require(group.max)?;
    condition(schema, table, &group.filter)
}

fn values(
    table: &Table,
    values: &[(&'static str, Value)],
    copy_limit: Option<i64>,
) -> Result<Option<i64>, DbError> {
    let mut explicit_key = None;
    for (i, (name, value)) in values.iter().enumerate() {
        if values[..i].iter().any(|(n, _)| n == name) {
            return fail(format!("{}.{name} is given twice", table.name));
        }
        let column = table.require(name)?;
        if column.ty == ColumnType::Key {
            let Some(limit) = copy_limit else {
                return fail(format!("{}.{name} is assigned by the database", table.name));
            };
            let Value::Int(key) = value else {
                return fail(format!("{}.{name} needs an integer key", table.name));
            };
            if *key <= 0 || *key > limit {
                return fail(format!("{}.{name} must be in 1..={limit}", table.name));
            }
            explicit_key = Some(*key);
        }
        if !column.ty.admits(value) {
            return fail(format!(
                "{}.{name} is a {:?}, not a {}",
                table.name,
                column.ty,
                value.kind()
            ));
        }
    }
    Ok(explicit_key)
}

pub(crate) fn insert(schema: &Schema, insert: &Insert) -> Result<(), DbError> {
    values(schema.require(insert.table)?, &insert.values, None).map(drop)
}

pub(crate) fn update(schema: &Schema, update: &Update) -> Result<(), DbError> {
    let table = schema.require(update.table)?;
    let set: Vec<_> = update
        .set
        .iter()
        .map(|(name, set)| match set {
            Assign::To(v) | Assign::IfNull(v) => (*name, v.clone()),
        })
        .collect();
    values(table, &set, None)?;
    if schema.search_partition(table.name).is_some()
        && table.key().is_none()
        && let [id] = table.primary_key.as_slice()
        && matches!(table.require(id)?.ty, ColumnType::Int | ColumnType::Bool)
        && update.set.iter().any(|(name, _)| name == id)
    {
        return fail(format!(
            "{}.{id} is the row ID of a partitioned table and cannot be updated",
            table.name
        ));
    }
    condition(schema, table, &update.filter)
}

pub(crate) fn delete(schema: &Schema, delete: &Delete) -> Result<(), DbError> {
    condition(schema, schema.require(delete.table)?, &delete.filter)
}

impl Schema {
    /// The type of `operand` read from a row of `table`.
    pub fn operand_type(&self, table: &Table, operand: &Operand) -> Result<ColumnType, DbError> {
        operand_type(self, table, operand)
    }

    /// Checks a condition on rows of `table`.
    pub fn check_condition(&self, table: &Table, condition: &Condition) -> Result<(), DbError> {
        self::condition(self, table, condition)
    }

    /// Checks a select: its table, fields, filter and order.
    pub fn check_select(&self, select: &Select) -> Result<(), DbError> {
        self::select(self, select)
    }

    /// Checks a search: its table is searchable, and its select fits.
    pub fn check_search(&self, search: &crate::search::Search) -> Result<(), DbError> {
        self::search(self, search)
    }

    /// Checks what a backend's side of a search is given: a select that
    /// fits, of a searchable table.
    pub fn check_search_select(&self, select: &Select) -> Result<(), DbError> {
        self::select(self, select)?;
        if self.require(select.table)?.search.is_none() {
            return Err(DbError::Schema(format!(
                "table {} is not searchable",
                select.table
            )));
        }
        if self.search_partition(select.table).is_some() {
            return fail(format!(
                "table {} requires a search partition",
                select.table
            ));
        }
        Ok(())
    }

    /// Checks a partitioned search and returns its partition column.
    pub fn check_partition_search_select(
        &self,
        select: &Select,
        partition: &Value,
    ) -> Result<&'static str, DbError> {
        self::select(self, select)?;
        let column = self.search_partition(select.table).ok_or_else(|| {
            DbError::Schema(format!(
                "table {} has no partitioned search index",
                select.table
            ))
        })?;
        if !matches!(partition, Value::Text(_)) {
            return fail("a search partition must be text".into());
        }
        Ok(column)
    }

    pub(crate) fn check_excerpt(&self, search: &crate::search::Search) -> Result<(), DbError> {
        if search.excerpt.words == 0 {
            return fail("an excerpt of no words".into());
        }
        Ok(())
    }

    /// Checks a count.
    pub fn check_count(&self, count: &Count) -> Result<(), DbError> {
        self::count(self, count)
    }

    /// Checks a group: its table and what it groups by.
    pub fn check_group(&self, group: &Group) -> Result<(), DbError> {
        self::group(self, group)
    }

    /// Checks an insert: its table, and each value against its column.
    pub fn check_insert(&self, insert: &Insert) -> Result<(), DbError> {
        self::insert(self, insert)
    }

    /// Validates an insert and returns its explicit key, when a replacement
    /// copy is authorized to supply one. For save or insert-unless-present,
    /// use `check_insert`.
    pub fn check_new_row(&self, insert: &Insert) -> Result<Option<i64>, DbError> {
        values(
            self.require(insert.table)?,
            &insert.values,
            self.copy_limit(insert.table),
        )
    }

    /// Checks an update: its table, filter and assignments, refusing an
    /// assignment to an increasing key or to the row ID of a table with a
    /// partitioned search index.
    pub fn check_update(&self, update: &Update) -> Result<(), DbError> {
        self::update(self, update)
    }

    /// Checks a delete: its table and filter.
    pub fn check_delete(&self, delete: &Delete) -> Result<(), DbError> {
        self::delete(self, delete)
    }
}
