use postgres::{Client, Error, Row};
use std::collections::HashMap;
use postgres_native_tls::MakeTlsConnector;
use native_tls::TlsConnector;

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub ordinal_position: i32,
    pub data_type: String,
    pub is_nullable: bool,
    pub column_default: Option<String>,
    pub character_maximum_length: Option<i32>,
    pub numeric_precision: Option<i32>,
    pub numeric_scale: Option<i32>,
}

impl Column {
    fn from_row(row: &Row) -> Self {
        Column {
            name: row.get("column_name"),
            ordinal_position: row.get("ordinal_position"),
            data_type: row.get("data_type"),
            is_nullable: row.get::<_, String>("is_nullable") == "YES",
            column_default: row.get("column_default"),
            character_maximum_length: row.get("character_maximum_length"),
            numeric_precision: row.get("numeric_precision"),
            numeric_scale: row.get("numeric_scale"),
        }
    }

    fn equals_ignoring_position(&self, other: &Column) -> bool {
        self.data_type == other.data_type
            && self.is_nullable == other.is_nullable
            && self.column_default == other.column_default
            && self.character_maximum_length == other.character_maximum_length
            && self.numeric_precision == other.numeric_precision
            && self.numeric_scale == other.numeric_scale
    }
}

#[derive(Debug, Clone)]
pub enum ColumnDiff {
    Added {
        column: Column,
        after_column: Option<String>,
    },
    Dropped {
        column: Column,
    },
    Modified {
        old: Column,
        new: Column,
    },
    Reordered {
        column: Column,
        old_position: i32,
        new_position: i32,
    },
}

impl ColumnDiff {
    fn to_ddl(&self, schema: &str, table: &str) -> Option<String> {
        let full_table = format!("{}.{}", schema, table);
        
        match self {
            ColumnDiff::Dropped { column } => {
                Some(format!("ALTER TABLE {} DROP COLUMN {};", full_table, column.name))
            }
            ColumnDiff::Modified { old, new } => {
                Self::generate_modification_ddl(&full_table, old, new)
            }
            ColumnDiff::Added { column, .. } => {
                Some(Self::generate_add_column_ddl(&full_table, column))
            }
            ColumnDiff::Reordered { .. } => None, // Postgres doesn't support reordering
        }
    }

    fn generate_modification_ddl(full_table: &str, old: &Column, new: &Column) -> Option<String> {
        let type_change = (old.data_type != new.data_type).then(|| {
            format!("ALTER TABLE {} ALTER COLUMN {} TYPE {};", 
                full_table, new.name, new.data_type)
        });

        let nullable_change = (old.is_nullable != new.is_nullable).then(|| {
            let constraint = if new.is_nullable { "DROP NOT NULL" } else { "SET NOT NULL" };
            format!("ALTER TABLE {} ALTER COLUMN {} {};", full_table, new.name, constraint)
        });

        let default_change = (old.column_default != new.column_default).then(|| {
            match &new.column_default {
                Some(default) => format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {};",
                    full_table, new.name, default
                ),
                None => format!(
                    "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                    full_table, new.name
                ),
            }
        });

        [type_change, nullable_change, default_change]
            .into_iter()
            .flatten()
            .next()
    }

    fn generate_add_column_ddl(full_table: &str, column: &Column) -> String {
        let nullable = if column.is_nullable { "" } else { " NOT NULL" };
        let default = column
            .column_default
            .as_ref()
            .map(|d| format!(" DEFAULT {}", d))
            .unwrap_or_default();

        format!(
            "ALTER TABLE {} ADD COLUMN {} {}{}{};",
            full_table, column.name, column.data_type, nullable, default
        )
    }

    fn order_priority(&self) -> u8 {
        match self {
            ColumnDiff::Dropped { .. } => 0,
            ColumnDiff::Modified { .. } => 1,
            ColumnDiff::Added { .. } => 2,
            ColumnDiff::Reordered { .. } => 3,
        }
    }
}

#[derive(Debug)]
pub struct TableDiff {
    pub table_name: String,
    pub schema_name: String,
    pub diffs: Vec<ColumnDiff>,
}

impl TableDiff {
    pub fn diff_tables(
        schema: &str,
        table: &str,
        source_columns: Vec<Column>,
        target_columns: Vec<Column>,
    ) -> Self {
        let source_map: HashMap<_, _> = source_columns
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();

        let target_map: HashMap<_, _> = target_columns
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();

        let dropped = Self::find_dropped(&source_columns, &target_map);
        let added = Self::find_added(&target_columns, &source_map);
        let modified = Self::find_modified(&target_columns, &source_map);
        let reordered = Self::find_reordered(&target_columns, &source_map);

        let diffs = dropped
            .chain(added)
            .chain(modified)
            .chain(reordered)
            .collect();

        TableDiff {
            table_name: table.to_string(),
            schema_name: schema.to_string(),
            diffs,
        }
    }

    fn find_dropped<'a>(
        source_columns: &'a [Column],
        target_map: &'a HashMap<&str, &'a Column>,
    ) -> impl Iterator<Item = ColumnDiff> + 'a {
        source_columns
            .iter()
            .filter(move |col| !target_map.contains_key(col.name.as_str()))
            .map(|col| ColumnDiff::Dropped { column: col.clone() })
    }

    fn find_added<'a>(
        target_columns: &'a [Column],
        source_map: &'a HashMap<&str, &'a Column>,
    ) -> impl Iterator<Item = ColumnDiff> + 'a {
        target_columns
            .iter()
            .filter(move |col| !source_map.contains_key(col.name.as_str()))
            .map(|col| {
                let after_column = (col.ordinal_position > 1)
                    .then(|| {
                        target_columns
                            .iter()
                            .find(|c| c.ordinal_position == col.ordinal_position - 1)
                            .map(|c| c.name.clone())
                    })
                    .flatten();

                ColumnDiff::Added {
                    column: col.clone(),
                    after_column,
                }
            })
    }

    fn find_modified<'a>(
        target_columns: &'a [Column],
        source_map: &'a HashMap<&str, &'a Column>,
    ) -> impl Iterator<Item = ColumnDiff> + 'a {
        target_columns
            .iter()
            .filter_map(move |col| {
                source_map
                    .get(col.name.as_str())
                    .filter(|source_col| !source_col.equals_ignoring_position(col))
                    .map(|source_col| ColumnDiff::Modified {
                        old: (*source_col).clone(),
                        new: col.clone(),
                    })
            })
    }

    fn find_reordered<'a>(
        target_columns: &'a [Column],
        source_map: &'a HashMap<&str, &'a Column>,
    ) -> impl Iterator<Item = ColumnDiff> + 'a {
        target_columns
            .iter()
            .filter_map(move |col| {
                source_map
                    .get(col.name.as_str())
                    .filter(|source_col| source_col.ordinal_position != col.ordinal_position)
                    .map(|source_col| ColumnDiff::Reordered {
                        column: col.clone(),
                        old_position: source_col.ordinal_position,
                        new_position: col.ordinal_position,
                    })
            })
    }

    pub fn generate_ddl(&self) -> Vec<String> {
        let mut sorted_diffs = self.diffs.clone();
        sorted_diffs.sort_by_key(|d| d.order_priority());

        sorted_diffs
            .iter()
            .filter_map(|diff| diff.to_ddl(&self.schema_name, &self.table_name))
            .collect()
    }
}

/// Fetch all columns for a specific table
pub fn fetch_table_columns(
    client: &mut Client,
    schema: &str,
    table: &str,
) -> Result<Vec<Column>, Error> {
    let query = "
        SELECT 
            column_name,
            ordinal_position,
            column_default,
            is_nullable,
            data_type,
            character_maximum_length,
            numeric_precision,
            numeric_scale
        FROM 
            information_schema.columns
        WHERE 
            table_schema = $1
            AND table_name = $2
        ORDER BY 
            ordinal_position
    ";

    client
        .query(query, &[&schema, &table])
        .map(|rows| rows.iter().map(Column::from_row).collect())
}

/// Fetch all columns for all tables in a schema
// pub fn fetch_schema_columns(
//     client: &mut Client,
//     schema: &str,
// ) -> Result<HashMap<String, Vec<Column>>, Error> {
//     let query = "
//         SELECT 
//             table_name,
//             column_name,
//             ordinal_position,
//             column_default,
//             is_nullable,
//             data_type,
//             character_maximum_length,
//             numeric_precision,
//             numeric_scale
//         FROM 
//             information_schema.columns
//         WHERE 
//             table_schema = $1
//         ORDER BY 
//             table_name,
//             ordinal_position
//     ";
//     client.query(query, &[&schema]).map(|rows| {
//         rows.iter().fold(HashMap::new(), |mut acc, row| {
//             let table_name: String = row.get("table_name");
//             acc.entry(table_name)
//                 .or_insert_with(Vec::new)
//                 .push(Column::from_row(row));
//             acc
//         })
//     })
// }

/// Compare two databases and generate DDL for a specific table
pub fn diff_table_across_databases(
    source_client: &mut Client,
    target_client: &mut Client,
    schema: &str,
    table: &str,
) -> Result<TableDiff, Error> {
    let source_columns = fetch_table_columns(source_client, schema, table)?;
    let target_columns = fetch_table_columns(target_client, schema, table)?;

    Ok(TableDiff::diff_tables(schema, table, source_columns, target_columns))
}

/// Diff entire schemas and generate all DDL statements
pub fn diff_schemas(
    source_client: &mut Client,
    target_client: &mut Client,
    schema: &str,
) -> Result<Vec<String>, Error> {
    // let source_tables = fetch_schema_columns(source_client, schema)?;
    // source_tables.iter().for_each(|x| println!("{:?}", x));
    // let target_tables = fetch_schema_columns(target_client, schema)?;
    // target_tables.iter().for_each(|x| println!("{:?}", x));

    // let all_tables: std::collections::HashSet<_> = source_tables
    //     .keys()
    //     .chain(target_tables.keys())
    //     .collect();

    // Ok(all_tables
    //     .into_iter()
    //     .filter_map(|table| {
    //         let source = source_tables.get(table).cloned().unwrap_or_default();
    //         let target = target_tables.get(table).cloned().unwrap_or_default();
            
    //         let diff = TableDiff::diff_tables(schema, table, source, target);
    //         (!diff.diffs.is_empty()).then(|| diff.generate_ddl())
    //     })
    //     .flatten()
    //     .collect())
    Ok([].to_vec())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source_user = std::env::var("SOURCE_USER")?;
    let source_password = std::env::var("SOURCE_PASSWORD")?;
    let source_host = std::env::var("SOURCE_HOST")?;
    let source_port = std::env::var("SOURCE_PORT")?;
    let source_dbname = std::env::var("SOURCE_DBNAME")?;

    let target_user = std::env::var("TARGET_USER")?;
    let target_password = std::env::var("TARGET_PASSWORD")?;
    let target_host = std::env::var("TARGET_HOST")?;
    let target_port = std::env::var("TARGET_PORT")?;
    let target_dbname = std::env::var("TARGET_DBNAME")?;
    
    let mut source = Client::connect(format!("postgresql://{source_user}:{source_password}@{source_host}:{source_port}/{source_dbname}").as_str(), postgres::NoTls)?;
    let mut target = Client::connect(format!("postgresql://{target_user}:{target_password}@{target_host}:{target_port}/{target_dbname}").as_str(), postgres::NoTls)?;
    
    // Diff a single table
    let diff = diff_table_across_databases(&mut source, &mut target, "public", "trash")?;
    diff.generate_ddl().iter().for_each(|stmt| println!("{}", stmt));
    
    // Diff entire schema
    let all_ddl = diff_schemas(&mut source, &mut target, "public")?;
    all_ddl.iter().for_each(|stmt| println!("{}", stmt));
    
    Ok(())
}
