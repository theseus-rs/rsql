use indexmap::IndexMap;
use indexmap::map::Values;

#[cfg(feature = "metadata-inference")]
use i18n_inflector::{InflectionRequest, LanguageProfile, LexicalClassId};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "sql-parse")]
use sqlparser::dialect::{self, Dialect};
#[cfg(feature = "sql-parse")]
use std::any::Any;

/// Metadata contains the catalog, schema, table, column, index, primary key, and foreign key
/// definitions for a data source.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Metadata {
    dialect: MetadataDialect,
    catalogs: IndexMap<String, Catalog>,
}

impl Metadata {
    /// Creates a new `Metadata` instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dialect: MetadataDialect::Generic,
            catalogs: IndexMap::new(),
        }
    }

    /// Creates a new `Metadata` instance with the specified dialect.
    #[cfg(feature = "sql-parse")]
    #[must_use]
    pub fn with_dialect(dialect: Box<dyn Dialect>) -> Self {
        Self {
            dialect: dialect.into(),
            catalogs: IndexMap::new(),
        }
    }

    /// Returns the dialect for the metadata.
    #[cfg(feature = "sql-parse")]
    #[must_use]
    pub fn dialect(&self) -> Box<dyn Dialect> {
        self.dialect.into()
    }

    /// Adds a catalog to the metadata.
    pub fn add(&mut self, catalog: Catalog) {
        self.catalogs.insert(catalog.name.clone(), catalog);
    }

    /// Returns an existing catalog or creates one when the server omitted it.
    pub fn get_or_insert_catalog(&mut self, name: String, current: bool) -> &mut Catalog {
        self.catalogs
            .entry(name)
            .or_insert_with_key(|key| Catalog::new(key, current))
    }

    /// Returns the catalog with the specified name without allocating.
    #[must_use]
    pub fn get<S: AsRef<str>>(&self, name: S) -> Option<&Catalog> {
        self.catalogs.get(name.as_ref())
    }

    /// Returns the mutable catalog with the specified name without allocating.
    #[must_use]
    pub fn get_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Catalog> {
        self.catalogs.get_mut(name.as_ref())
    }

    /// Returns the current catalog.
    #[must_use]
    pub fn current_catalog(&self) -> Option<&Catalog> {
        self.catalogs.values().find(|catalog| catalog.current)
    }

    /// Returns an iterator over the catalogs in the metadata (zero allocation).
    #[must_use]
    pub fn catalogs(&self) -> Values<'_, String, Catalog> {
        self.catalogs.values()
    }

    /// Returns the current schema of the current catalog.
    #[must_use]
    pub fn current_catalog_schema(&self) -> Option<&Schema> {
        let catalog = self.current_catalog()?;
        catalog.current_schema()
    }

    /// Infers primary keys for all schemas in all catalogs.
    #[cfg(feature = "metadata-inference")]
    pub fn infer_primary_keys(&mut self, language_profile: &LanguageProfile) {
        for catalog in self.catalogs.values_mut() {
            for schema in catalog.schemas.values_mut() {
                schema.infer_primary_keys(language_profile);
            }
        }
    }

    /// Infers foreign keys for all schemas in all catalogs.
    #[cfg(feature = "metadata-inference")]
    pub fn infer_foreign_keys(&mut self, language_profile: &LanguageProfile) {
        for catalog in self.catalogs.values_mut() {
            for schema in catalog.schemas.values_mut() {
                schema.infer_foreign_keys(language_profile);
            }
        }
    }
}

/// Catalog contains the schemas in a data source.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Catalog {
    name: String,
    current: bool,
    schemas: IndexMap<String, Schema>,
}

impl Catalog {
    /// Creates a new `Catalog` instance.
    pub fn new<S: Into<String>>(name: S, current: bool) -> Self {
        Self {
            name: name.into(),
            current,
            schemas: IndexMap::new(),
        }
    }

    /// Returns the name of the catalog.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether the catalog is the current catalog.
    #[must_use]
    pub const fn current(&self) -> bool {
        self.current
    }

    /// Sets the current catalog.
    pub const fn set_current(&mut self, current: bool) {
        self.current = current;
    }

    /// Adds a schema to the catalog.
    pub fn add(&mut self, schema: Schema) {
        self.schemas.insert(schema.name.clone(), schema);
    }

    /// Returns an existing schema or creates one when the server omitted it.
    pub fn get_or_insert_schema(&mut self, name: String, current: bool) -> &mut Schema {
        self.schemas
            .entry(name)
            .or_insert_with_key(|key| Schema::new(key, current))
    }

    /// Returns the schema with the specified name without allocating.
    #[must_use]
    pub fn get<S: AsRef<str>>(&self, name: S) -> Option<&Schema> {
        self.schemas.get(name.as_ref())
    }

    /// Returns the mutable schema with the specified name without allocating.
    #[must_use]
    pub fn get_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Schema> {
        self.schemas.get_mut(name.as_ref())
    }

    /// Returns the current schema in the catalog.
    #[must_use]
    pub fn current_schema(&self) -> Option<&Schema> {
        self.schemas.values().find(|schema| schema.current)
    }

    /// Returns an iterator over the schemas in the catalog (zero allocation).
    #[must_use]
    pub fn schemas(&self) -> Values<'_, String, Schema> {
        self.schemas.values()
    }
}

/// Schema contains the table, view, column, index, primary key, and foreign key definitions for a
/// schema in a data source.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Schema {
    name: String,
    current: bool,
    tables: IndexMap<String, Table>,
    views: IndexMap<String, View>,
}

impl Schema {
    /// Creates a new `Schema` instance.
    pub fn new<S: Into<String>>(name: S, current: bool) -> Self {
        Self {
            name: name.into(),
            current,
            tables: IndexMap::new(),
            views: IndexMap::new(),
        }
    }

    /// Returns the name of the schema.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether the schema is the current schema.
    #[must_use]
    pub const fn current(&self) -> bool {
        self.current
    }

    /// Sets the current schema.
    pub const fn set_current(&mut self, current: bool) {
        self.current = current;
    }

    /// Adds a table to the schema.
    pub fn add(&mut self, table: Table) {
        self.tables.insert(table.name.clone(), table);
    }

    /// Returns the table with the specified name without allocating.
    #[must_use]
    pub fn get<S: AsRef<str>>(&self, name: S) -> Option<&Table> {
        self.tables.get(name.as_ref())
    }

    /// Returns the mutable table with the specified name without allocating.
    #[must_use]
    pub fn get_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Table> {
        self.tables.get_mut(name.as_ref())
    }

    /// Returns an iterator over the tables in the schema (zero allocation).
    #[must_use]
    pub fn tables(&self) -> Values<'_, String, Table> {
        self.tables.values()
    }

    /// Iterates over the tables in place while populating their metadata.
    pub fn tables_mut(&mut self) -> impl Iterator<Item = &mut Table> {
        self.tables.values_mut()
    }

    /// Adds a view to the schema.
    pub fn add_view(&mut self, view: View) {
        self.views.insert(view.name.clone(), view);
    }

    /// Returns the view with the specified name without allocating.
    #[must_use]
    pub fn get_view<S: AsRef<str>>(&self, name: S) -> Option<&View> {
        self.views.get(name.as_ref())
    }

    /// Returns the mutable view with the specified name without allocating.
    #[must_use]
    pub fn get_view_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut View> {
        self.views.get_mut(name.as_ref())
    }

    /// Returns an iterator over the views in the schema (zero allocation).
    #[must_use]
    pub fn views(&self) -> Values<'_, String, View> {
        self.views.values()
    }

    /// Infers primary keys for tables that don't have one declared.
    #[cfg(feature = "metadata-inference")]
    pub fn infer_primary_keys(&mut self, language_profile: &LanguageProfile) {
        for (table_name, table) in &mut self.tables {
            if table.primary_key.is_some() {
                continue;
            }

            if let Some(column) = table.find_column_case_insensitive("id")
                && column.not_null()
            {
                let pk_name = format!("inferred_{table_name}_pk");
                let pk = PrimaryKey::new(pk_name, vec![column.name().to_string()], true);
                table.set_primary_key(pk);
                continue;
            }

            if let Some(column) = table.columns.values().find(|column| {
                column.not_null()
                    && column
                        .name()
                        .to_ascii_lowercase()
                        .strip_suffix("_id")
                        .is_some_and(|prefix| {
                            prefix.eq_ignore_ascii_case(table_name)
                                || is_plural_of(language_profile, prefix, table_name)
                        })
            }) {
                let pk_name = format!("inferred_{table_name}_pk");
                let pk = PrimaryKey::new(pk_name, vec![column.name().to_string()], true);
                table.set_primary_key(pk);
            }
        }
    }

    /// Infers foreign keys for all tables in the schema based on column naming conventions.
    #[cfg(feature = "metadata-inference")]
    pub fn infer_foreign_keys(&mut self, language_profile: &LanguageProfile) {
        // Resolve references with a shared borrow before updating the tables in order.
        let mut keys = Vec::with_capacity(self.tables.len());
        for (table_name, table) in &self.tables {
            let mut inferred_fks = Vec::new();
            let existing_fk_columns: Vec<String> = table
                .foreign_keys
                .values()
                .flat_map(|fk| fk.columns.clone())
                .collect();

            for column in table.columns.values() {
                let column_name = column.name();
                let col_name_lower = column_name.to_ascii_lowercase();
                let Some(prefix) = col_name_lower.strip_suffix("_id") else {
                    continue;
                };
                if existing_fk_columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(column_name))
                {
                    continue;
                }
                let eligible_table = |candidate: &&Table| {
                    !candidate.name().eq_ignore_ascii_case(table_name)
                        && candidate.find_column_case_insensitive("id").is_some()
                };
                let ref_table = self
                    .tables
                    .values()
                    .filter(eligible_table)
                    .find(|candidate| candidate.name().eq_ignore_ascii_case(prefix))
                    .or_else(|| {
                        self.tables
                            .values()
                            .filter(eligible_table)
                            .find(|candidate| {
                                is_plural_of(language_profile, prefix, candidate.name())
                            })
                    });

                if let Some(ref_table) = ref_table {
                    let fk_name = format!("inferred_{table_name}_{column_name}_fk");
                    inferred_fks.push(ForeignKey::new(
                        fk_name,
                        vec![column_name.to_string()],
                        ref_table.name().to_string(),
                        vec!["id".to_string()],
                        true,
                    ));
                }
            }
            keys.push(inferred_fks);
        }
        for (table, inferred_fks) in self.tables.values_mut().zip(keys) {
            for fk in inferred_fks {
                table.add_foreign_key(fk);
            }
        }
    }
}

#[cfg(feature = "metadata-inference")]
fn is_plural_of(language_profile: &LanguageProfile, lemma: &str, name: &str) -> bool {
    let inflects_to_name = |request| {
        language_profile
            .inflect(request)
            .is_ok_and(|forms| forms.iter().any(|form| form.eq_ignore_ascii_case(name)))
    };

    inflects_to_name(InflectionRequest::plural(lemma))
        || language_profile
            .capabilities()
            .lexical_classes()
            .iter()
            .any(|class| {
                inflects_to_name(
                    InflectionRequest::plural(lemma).lexical_class(LexicalClassId::new(class.id())),
                )
            })
}

/// Table contains the column, index, primary key, and foreign key definitions for a table.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Table {
    name: String,
    columns: IndexMap<String, Column>,
    indexes: IndexMap<String, Index>,
    primary_key: Option<PrimaryKey>,
    foreign_keys: IndexMap<String, ForeignKey>,
}

impl Table {
    /// Creates a new `Table` instance.
    pub fn new<S: Into<String>>(name: S) -> Self {
        Self {
            name: name.into(),
            columns: IndexMap::new(),
            indexes: IndexMap::new(),
            primary_key: None,
            foreign_keys: IndexMap::new(),
        }
    }

    /// Returns the name of the table.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Adds a column to the table.
    pub fn add_column(&mut self, column: Column) {
        self.columns.insert(column.name.clone(), column);
    }

    /// Returns an iterator over the columns in the table (zero allocation).
    #[must_use]
    pub fn columns(&self) -> Values<'_, String, Column> {
        self.columns.values()
    }

    /// Returns the column with the specified name without allocating.
    #[must_use]
    pub fn get_column<S: AsRef<str>>(&self, name: S) -> Option<&Column> {
        self.columns.get(name.as_ref())
    }

    #[cfg(feature = "metadata-inference")]
    fn find_column_case_insensitive(&self, name: &str) -> Option<&Column> {
        self.columns
            .values()
            .find(|column| column.name.eq_ignore_ascii_case(name))
    }

    /// Returns the mutable column with the specified name without allocating.
    #[must_use]
    pub fn get_column_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Column> {
        self.columns.get_mut(name.as_ref())
    }

    /// Adds an index to the table.
    pub fn add_index(&mut self, index: Index) {
        self.indexes.insert(index.name.clone(), index);
    }

    /// Returns the index with the specified name without allocating.
    #[must_use]
    pub fn get_index<S: AsRef<str>>(&self, name: S) -> Option<&Index> {
        self.indexes.get(name.as_ref())
    }

    /// Returns the mutable index with the specified name without allocating.
    #[must_use]
    pub fn get_index_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Index> {
        self.indexes.get_mut(name.as_ref())
    }

    /// Returns an iterator over the indexes in the table (zero allocation).
    #[must_use]
    pub fn indexes(&self) -> Values<'_, String, Index> {
        self.indexes.values()
    }

    /// Sets the primary key for the table.
    pub fn set_primary_key(&mut self, primary_key: PrimaryKey) {
        self.primary_key = Some(primary_key);
    }

    /// Returns the primary key of the table.
    #[must_use]
    pub const fn primary_key(&self) -> Option<&PrimaryKey> {
        self.primary_key.as_ref()
    }

    /// Adds a foreign key to the table.
    pub fn add_foreign_key(&mut self, foreign_key: ForeignKey) {
        self.foreign_keys
            .insert(foreign_key.name.clone(), foreign_key);
    }

    /// Returns the foreign key with the specified name without allocating.
    #[must_use]
    pub fn get_foreign_key<S: AsRef<str>>(&self, name: S) -> Option<&ForeignKey> {
        self.foreign_keys.get(name.as_ref())
    }

    /// Returns the mutable foreign key with the specified name without allocating.
    #[must_use]
    pub fn get_foreign_key_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut ForeignKey> {
        self.foreign_keys.get_mut(name.as_ref())
    }

    /// Returns an iterator over the foreign keys in the table (zero allocation).
    #[must_use]
    pub fn foreign_keys(&self) -> Values<'_, String, ForeignKey> {
        self.foreign_keys.values()
    }
}

/// View contains the column definitions for a view in a schema.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct View {
    name: String,
    columns: IndexMap<String, Column>,
}

impl View {
    /// Creates a new `View` instance.
    pub fn new<S: Into<String>>(name: S) -> Self {
        Self {
            name: name.into(),
            columns: IndexMap::new(),
        }
    }

    /// Returns the name of the view.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Adds a column to the view.
    pub fn add_column(&mut self, column: Column) {
        self.columns.insert(column.name.clone(), column);
    }

    /// Returns an iterator over the columns of the view (zero allocation).
    #[must_use]
    pub fn columns(&self) -> Values<'_, String, Column> {
        self.columns.values()
    }

    /// Returns the column with the specified name without allocating.
    #[must_use]
    pub fn get_column<S: AsRef<str>>(&self, name: S) -> Option<&Column> {
        self.columns.get(name.as_ref())
    }

    /// Returns the mutable column with the specified name without allocating.
    #[must_use]
    pub fn get_column_mut<S: AsRef<str>>(&mut self, name: S) -> Option<&mut Column> {
        self.columns.get_mut(name.as_ref())
    }
}

/// Column contains the definition for a column in a table.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Column {
    name: String,
    data_type: String,
    not_null: bool,
    default: Option<String>,
}

impl Column {
    /// Creates a new `Column` instance.
    pub fn new<S: Into<String>>(name: S, data_type: S, not_null: bool, default: Option<S>) -> Self {
        Self {
            name: name.into(),
            data_type: data_type.into(),
            not_null,
            default: default.map(Into::into),
        }
    }

    /// Returns the name of the column.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the data type of the column.
    #[must_use]
    pub fn data_type(&self) -> &str {
        &self.data_type
    }

    /// Returns whether the column is not null.
    #[must_use]
    pub const fn not_null(&self) -> bool {
        self.not_null
    }

    /// Returns the default value of the column.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "returns the SQL column default value, distinct from Default::default"
    )]
    pub fn default(&self) -> Option<&str> {
        self.default.as_deref()
    }
}

/// Index contains the definition for an index on a table.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Index {
    name: String,
    columns: Vec<String>,
    unique: bool,
}

impl Index {
    /// Creates a new `Index` instance.
    pub fn new<S: Into<String>>(name: S, columns: Vec<S>, unique: bool) -> Self {
        Self {
            name: name.into(),
            columns: columns.into_iter().map(Into::into).collect(),
            unique,
        }
    }

    /// Returns the name of the index.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Adds a column to the index.
    pub fn add_column<S: Into<String>>(&mut self, column: S) {
        self.columns.push(column.into());
    }

    /// The columns in the index.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Returns whether the index is unique.
    #[must_use]
    pub const fn unique(&self) -> bool {
        self.unique
    }
}

/// `PrimaryKey` contains the definition for a primary key constraint on a table.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PrimaryKey {
    name: String,
    columns: Vec<String>,
    inferred: bool,
}

impl PrimaryKey {
    /// Creates a new `PrimaryKey` instance.
    pub fn new<S: Into<String>>(name: S, columns: Vec<S>, inferred: bool) -> Self {
        Self {
            name: name.into(),
            columns: columns.into_iter().map(Into::into).collect(),
            inferred,
        }
    }

    /// Returns the name of the primary key.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the columns in the primary key.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Returns whether the primary key was inferred rather than declared.
    #[must_use]
    pub const fn inferred(&self) -> bool {
        self.inferred
    }
}

/// `ForeignKey` contains the definition for a foreign key constraint on a table.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ForeignKey {
    name: String,
    columns: Vec<String>,
    referenced_table: String,
    referenced_columns: Vec<String>,
    inferred: bool,
}

impl ForeignKey {
    /// Creates a new `ForeignKey` instance.
    pub fn new<S: Into<String>>(
        name: S,
        columns: Vec<S>,
        referenced_table: S,
        referenced_columns: Vec<S>,
        inferred: bool,
    ) -> Self {
        Self {
            name: name.into(),
            columns: columns.into_iter().map(Into::into).collect(),
            referenced_table: referenced_table.into(),
            referenced_columns: referenced_columns.into_iter().map(Into::into).collect(),
            inferred,
        }
    }

    /// Returns the name of the foreign key.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the local columns in the foreign key.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Returns the referenced table name.
    #[must_use]
    pub fn referenced_table(&self) -> &str {
        &self.referenced_table
    }

    /// Returns the referenced columns in the foreign key.
    #[must_use]
    pub fn referenced_columns(&self) -> &[String] {
        &self.referenced_columns
    }

    /// Returns whether the foreign key was inferred rather than declared.
    #[must_use]
    pub const fn inferred(&self) -> bool {
        self.inferred
    }
}

#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
enum MetadataDialect {
    Ansi,
    BigQuery,
    ClickHouse,
    Databricks,
    DuckDb,
    #[default]
    Generic,
    Hive,
    MsSql,
    MySql,
    PostgreSql,
    Redshift,
    SQLite,
    Snowflake,
}

#[cfg(feature = "sql-parse")]
impl From<Box<dyn Dialect>> for MetadataDialect {
    fn from(dialect: Box<dyn Dialect>) -> Self {
        let any: &dyn Any = &*dialect;
        if any.is::<dialect::AnsiDialect>() {
            Self::Ansi
        } else if any.is::<dialect::BigQueryDialect>() {
            Self::BigQuery
        } else if any.is::<dialect::ClickHouseDialect>() {
            Self::ClickHouse
        } else if any.is::<dialect::DatabricksDialect>() {
            Self::Databricks
        } else if any.is::<dialect::DuckDbDialect>() {
            Self::DuckDb
        } else if any.is::<dialect::HiveDialect>() {
            Self::Hive
        } else if any.is::<dialect::MsSqlDialect>() {
            Self::MsSql
        } else if any.is::<dialect::MySqlDialect>() {
            Self::MySql
        } else if any.is::<dialect::PostgreSqlDialect>() {
            Self::PostgreSql
        } else if any.is::<dialect::RedshiftSqlDialect>() {
            Self::Redshift
        } else if any.is::<dialect::SQLiteDialect>() {
            Self::SQLite
        } else if any.is::<dialect::SnowflakeDialect>() {
            Self::Snowflake
        } else {
            Self::Generic
        }
    }
}

#[cfg(feature = "sql-parse")]
impl From<MetadataDialect> for Box<dyn Dialect> {
    fn from(dialect: MetadataDialect) -> Self {
        match dialect {
            MetadataDialect::Ansi => Box::new(dialect::AnsiDialect {}),
            MetadataDialect::BigQuery => Box::new(dialect::BigQueryDialect {}),
            MetadataDialect::ClickHouse => Box::new(dialect::ClickHouseDialect {}),
            MetadataDialect::Databricks => Box::new(dialect::DatabricksDialect {}),
            MetadataDialect::DuckDb => Box::new(dialect::DuckDbDialect {}),
            MetadataDialect::Generic => Box::new(dialect::GenericDialect {}),
            MetadataDialect::Hive => Box::new(dialect::HiveDialect {}),
            MetadataDialect::MsSql => Box::new(dialect::MsSqlDialect {}),
            MetadataDialect::MySql => Box::new(dialect::MySqlDialect {}),
            MetadataDialect::PostgreSql => Box::new(dialect::PostgreSqlDialect {}),
            MetadataDialect::Redshift => Box::new(dialect::RedshiftSqlDialect {}),
            MetadataDialect::SQLite => Box::new(dialect::SQLiteDialect {}),
            MetadataDialect::Snowflake => Box::new(dialect::SnowflakeDialect {}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_metadata() -> Metadata {
        let mut metadata = Metadata::new();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);

        let mut table = Table::new("users");
        table.add_column(Column::new("id", "INTEGER", true, None));
        table.add_column(Column::new("email", "TEXT", false, Some("''")));
        let mut idx = Index::new("idx_email", vec!["email"], true);
        idx.add_column("id");
        table.add_index(idx);
        table.set_primary_key(PrimaryKey::new("pk_users", vec!["id"], false));
        table.add_foreign_key(ForeignKey::new(
            "fk_org",
            vec!["org_id"],
            "orgs",
            vec!["id"],
            false,
        ));
        schema.add(table);

        let mut view = View::new("active_users");
        view.add_column(Column::new("id", "INTEGER", true, None));
        schema.add_view(view);

        catalog.add(schema);
        metadata.add(catalog);
        metadata
    }

    #[test]
    fn test_metadata_catalog_schema_view_accessors() {
        let mut metadata = build_sample_metadata();
        assert_eq!(metadata.catalogs().count(), 1);
        assert!(metadata.current_catalog().is_some());
        assert_eq!(
            metadata.current_catalog_schema().map(Schema::name),
            Some("public")
        );
        assert!(metadata.get("missing").is_none());

        let cat = metadata.get_mut("main").expect("catalog");
        assert_eq!(cat.name(), "main");
        assert!(cat.current());
        assert_eq!(cat.schemas().count(), 1);
        assert!(cat.get("public").is_some());

        let schema = cat.get_mut("public").expect("schema");
        assert_eq!(schema.name(), "public");
        assert!(schema.current());
        assert_eq!(schema.tables().count(), 1);
        assert_eq!(schema.views().count(), 1);
        assert!(schema.get("users").is_some());

        let view = schema.get_view("active_users").expect("view");
        assert_eq!(view.name(), "active_users");
        assert_eq!(view.columns().count(), 1);
        assert!(view.get_column("id").is_some());
        let view_mut = schema.get_view_mut("active_users").expect("view mut");
        assert!(view_mut.get_column_mut("id").is_some());

        schema.set_current(false);
        assert!(!schema.current());
        assert!(cat.current_schema().is_none());
        cat.set_current(false);
        assert!(!cat.current());
        assert!(metadata.current_catalog().is_none());
        assert!(metadata.current_catalog_schema().is_none());
    }

    #[test]
    fn test_metadata_table_column_index_and_keys_accessors() {
        let mut metadata = build_sample_metadata();
        let table = metadata
            .get_mut("main")
            .and_then(|c| c.get_mut("public"))
            .and_then(|s| s.get_mut("users"))
            .expect("table");
        assert_eq!(table.name(), "users");
        assert_eq!(table.columns().count(), 2);
        assert_eq!(table.indexes().count(), 1);
        assert_eq!(table.foreign_keys().count(), 1);

        let email_col = table.get_column("email").expect("email col");
        assert_eq!(email_col.name(), "email");
        assert_eq!(email_col.data_type(), "TEXT");
        assert!(!email_col.not_null());
        assert_eq!(email_col.default(), Some("''"));
        assert!(table.get_column_mut("email").is_some());

        let idx = table.get_index("idx_email").expect("index");
        assert_eq!(idx.name(), "idx_email");
        assert_eq!(idx.columns(), &["email", "id"]);
        assert!(idx.unique());
        assert!(table.get_index_mut("idx_email").is_some());

        let pk = table.primary_key().expect("pk");
        assert_eq!(pk.name(), "pk_users");
        assert_eq!(pk.columns(), &["id"]);
        assert!(!pk.inferred());

        let fk = table.get_foreign_key("fk_org").expect("fk");
        assert_eq!(fk.name(), "fk_org");
        assert_eq!(fk.columns(), &["org_id"]);
        assert_eq!(fk.referenced_table(), "orgs");
        assert_eq!(fk.referenced_columns(), &["id"]);
        assert!(!fk.inferred());
        assert!(table.get_foreign_key_mut("fk_org").is_some());
    }

    #[test]
    fn test_metadata_defaults() {
        let meta = Metadata::default();
        assert_eq!(meta.catalogs().count(), 0);
        let cat = Catalog::default();
        assert_eq!(cat.name(), "");
        let schema = Schema::default();
        assert_eq!(schema.name(), "");
        let table = Table::default();
        assert_eq!(table.name(), "");
        let view = View::default();
        assert_eq!(view.name(), "");
        let col = <Column as Default>::default();
        assert_eq!(col.default(), None);
        let idx = Index::default();
        assert_eq!(idx.columns().len(), 0);
        let pk = PrimaryKey::default();
        assert_eq!(pk.columns().len(), 0);
        let fk = ForeignKey::default();
        assert_eq!(fk.columns().len(), 0);
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_metadata_dialects_roundtrip() {
        let dialects: Vec<Box<dyn Dialect>> = vec![
            Box::new(dialect::AnsiDialect {}),
            Box::new(dialect::BigQueryDialect {}),
            Box::new(dialect::ClickHouseDialect {}),
            Box::new(dialect::DatabricksDialect {}),
            Box::new(dialect::DuckDbDialect {}),
            Box::new(dialect::GenericDialect {}),
            Box::new(dialect::HiveDialect {}),
            Box::new(dialect::MsSqlDialect {}),
            Box::new(dialect::MySqlDialect {}),
            Box::new(dialect::PostgreSqlDialect {}),
            Box::new(dialect::RedshiftSqlDialect {}),
            Box::new(dialect::SQLiteDialect {}),
            Box::new(dialect::SnowflakeDialect {}),
            // Unmapped dialect falls back to Generic
            Box::new(dialect::OracleDialect {}),
        ];

        for d in dialects {
            let meta = Metadata::with_dialect(d);
            let roundtripped = meta.dialect();
            let _ = roundtripped.is_identifier_start('a');
        }
    }

    #[cfg(feature = "metadata-inference")]
    #[test]
    fn test_metadata_infer_primary_and_foreign_keys() -> crate::Result<()> {
        let profile = i18n_inflector::language_profile("en")?;
        let mut metadata = Metadata::new();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);

        // 1. Table with declared PK (should be kept untouched)
        let mut declared = Table::new("accounts");
        declared.add_column(Column::new("id", "INT", true, None));
        declared.set_primary_key(PrimaryKey::new("declared_pk", vec!["id"], false));
        schema.add(declared);

        // 2. Table with NOT NULL "ID" -> inferred PK
        let mut users = Table::new("users");
        users.add_column(Column::new("ID", "INT", true, None));
        users.add_column(Column::new("user_id", "INT", false, None)); // self-ref ignored
        schema.add(users);

        // 3. Table with NOT NULL "<singular>_id" plural match (categories -> category_id)
        let mut categories = Table::new("categories");
        categories.add_column(Column::new("category_id", "INT", true, None));
        schema.add(categories);

        // 4. Table with exact "<table_name>_id" and FK columns
        let mut order = Table::new("order");
        order.add_column(Column::new("order_id", "INT", true, None));
        order.add_column(Column::new("user_id", "INT", false, None)); // plural FK -> users
        order.add_column(Column::new("account_id", "INT", false, None)); // already has FK
        order.add_column(Column::new("status", "TEXT", false, None)); // non-_id ignored
        order.add_column(Column::new("org_id", "INT", false, None)); // exact match -> org
        order.add_column(Column::new("ghost_id", "INT", false, None)); // no target table
        order.add_foreign_key(ForeignKey::new(
            "existing_fk",
            vec!["account_id"],
            "accounts",
            vec!["id"],
            false,
        ));
        schema.add(order);

        // 5. Singular target table "org" with id column
        let mut org = Table::new("org");
        org.add_column(Column::new("id", "INT", false, None)); // nullable id -> no PK inferred
        schema.add(org);

        catalog.add(schema);
        metadata.add(catalog);

        metadata.infer_primary_keys(profile);
        metadata.infer_foreign_keys(profile);

        let sch = metadata
            .get("main")
            .and_then(|c| c.get("public"))
            .expect("schema");
        assert_eq!(
            sch.get("accounts")
                .and_then(Table::primary_key)
                .map(PrimaryKey::name),
            Some("declared_pk")
        );
        let users_pk = sch
            .get("users")
            .and_then(Table::primary_key)
            .expect("users pk");
        assert!(users_pk.inferred());
        assert_eq!(users_pk.columns(), &["ID"]);

        let cat_pk = sch
            .get("categories")
            .and_then(Table::primary_key)
            .expect("cat pk");
        assert!(cat_pk.inferred());
        assert_eq!(cat_pk.columns(), &["category_id"]);

        let order_tbl = sch.get("order").expect("order");
        assert_eq!(
            order_tbl.primary_key().map(PrimaryKey::columns),
            Some(&["order_id".to_string()][..])
        );
        assert!(
            order_tbl
                .get_foreign_key("inferred_order_user_id_fk")
                .is_some()
        );
        assert!(
            order_tbl
                .get_foreign_key("inferred_order_org_id_fk")
                .is_some()
        );
        assert!(
            order_tbl
                .get_foreign_key("inferred_order_account_id_fk")
                .is_none()
        );
        assert!(
            order_tbl
                .get_foreign_key("inferred_order_ghost_id_fk")
                .is_none()
        );

        assert!(sch.get("org").and_then(Table::primary_key).is_none());
        assert_eq!(sch.get("users").expect("users").foreign_keys().count(), 0);
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_metadata_serde_roundtrip() -> serde_json::Result<()> {
        let metadata = build_sample_metadata();
        let json = serde_json::to_string(&metadata)?;
        let decoded: Metadata = serde_json::from_str(&json)?;
        assert_eq!(decoded.catalogs().count(), 1);
        assert!(decoded.get("main").is_some());
        Ok(())
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_metadata_dialect_roundtrip() {
        let dialects: Vec<Box<dyn Dialect>> = vec![
            Box::new(dialect::GenericDialect),
            Box::new(dialect::MySqlDialect {}),
            Box::new(dialect::PostgreSqlDialect {}),
            Box::new(dialect::MsSqlDialect {}),
            Box::new(dialect::RedshiftSqlDialect {}),
            Box::new(dialect::SQLiteDialect {}),
            Box::new(dialect::DuckDbDialect {}),
            Box::new(dialect::SnowflakeDialect {}),
        ];
        for dialect in dialects {
            let expected_id = (*dialect).type_id();
            let md = MetadataDialect::from(dialect);
            let roundtrip: Box<dyn Dialect> = md.into();
            assert_eq!((*roundtrip).type_id(), expected_id);
        }
    }

    #[test]
    fn test_metadata_set_current() {
        let mut catalog = Catalog::new("c1", false);
        assert!(!catalog.current());
        catalog.set_current(true);
        assert!(catalog.current());

        let mut schema = Schema::new("s1", false);
        assert!(!schema.current());
        schema.set_current(true);
        assert!(schema.current());
    }
}
