//! What commands print: one value as JSON or YAML (as YAML in table mode,
//! where one item has no table), and a list as a table in table mode.

use std::fmt::Display;

use serde::Serialize;
use tabled::{builder::Builder, settings::Style};
use uuid::Uuid;

#[derive(clap::ValueEnum, Clone, Copy)]
pub enum OutputFormat {
    Table,
    Json,
    Yaml,
}

pub fn emit<T: Serialize + ?Sized>(value: &T, format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(value)?),
        OutputFormat::Table | OutputFormat::Yaml => print!("{}", serde_yaml::to_string(value)?),
    }
    Ok(())
}

/// How a list's items show in a table.
pub trait Row {
    const HEADERS: &'static [&'static str];
    fn cells(&self) -> Vec<String>;
}

/// Implements [`Row`]: each column a header and how `$item` shows in it.
macro_rules! row {
    ($type:ty, |$item:ident| { $($header:literal: $cell:expr),+ $(,)? }) => {
        impl $crate::output::Row for $type {
            const HEADERS: &'static [&'static str] = &[$($header),+];
            fn cells(&self) -> Vec<String> {
                let $item = self;
                vec![$($cell.to_string()),+]
            }
        }
    };
}
pub(crate) use row;

pub fn emit_list<T: Serialize + Row>(items: &[T], format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Table => {
            let mut table = Builder::default();
            table.push_record(T::HEADERS.iter().copied());
            for item in items {
                table.push_record(item.cells());
            }
            println!("{}", table.build().with(Style::psql()));
            Ok(())
        }
        OutputFormat::Json | OutputFormat::Yaml => emit(items, format),
    }
}

/// What a create made: a line in table mode, its ID otherwise.
pub fn created(what: &str, id: Uuid, format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Table => {
            println!("Created {what}: {id}");
            Ok(())
        }
        OutputFormat::Json | OutputFormat::Yaml => emit(&serde_json::json!({ "id": id }), format),
    }
}

/// `value`, or - for none.
pub fn or_dash<T: Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_string(), |value| value.to_string())
}

/// A byte count in binary units, such as 1.5G.
pub fn bytes(bytes: i64) -> String {
    const UNITS: [(&str, i64); 3] = [("G", 1 << 30), ("M", 1 << 20), ("K", 1 << 10)];
    match UNITS.iter().find(|&&(_, unit)| bytes >= unit) {
        Some(&(suffix, unit)) => format!("{:.1}{suffix}", bytes as f64 / unit as f64),
        None => format!("{bytes}B"),
    }
}
