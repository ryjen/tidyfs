use crate::db::Database;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::params;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct TopQuery {
    pub scan_id: Option<i64>,
    pub limit: usize,
    pub depth: Option<usize>,
    pub root: Option<PathBuf>,
}

#[derive(Debug)]
struct TopRow {
    path: PathBuf,
    allocated_size: u64,
    total_size: u64,
    file_count: u64,
    dir_count: u64,
    symlink_count: u64,
}

pub fn print_top(database: &Database, query: TopQuery, json: bool) -> Result<()> {
    let scan = match query.scan_id {
        Some(id) => database.get_scan(id)?,
        None => database.latest_completed_scan()?,
    };

    let rows = load_rows(database, scan.id)?;
    let root_filter = query
        .root
        .as_ref()
        .map(|p| util::normalize_path_best_effort(p));

    let mut filtered: Vec<_> = rows
        .into_iter()
        .filter(|row| match &root_filter {
            Some(root) => row.path.starts_with(root),
            None => true,
        })
        .filter(|row| match query.depth {
            Some(max_depth) => relative_depth(&scan.root_path, &row.path)
                .map(|depth| depth <= max_depth)
                .unwrap_or(false),
            None => true,
        })
        .collect();

    filtered.sort_by_key(|entry| std::cmp::Reverse(entry.allocated_size));
    filtered.truncate(query.limit);

    if json {
        // This is a read-only presentation contract over indexed directory facts.
        // JSON does not change scan, policy, planning, or cleanup authority.
        const TOP_SCHEMA: &str = "tidyfs.cli.top/v1";
        let filter_root = root_filter
            .as_deref()
            .map(|path| path.to_str().context("JSON requires a UTF-8 filter root"))
            .transpose()?;
        let report = serde_json::json!({
            "schema": TOP_SCHEMA,
            "command": "top",
            "scan_id": scan.id,
            "scan_root": scan.root_path,
            "filter_root": filter_root,
            "rows": filtered.iter().map(|row| serde_json::json!({
                "path": row.path,
                "allocated_size_bytes": row.allocated_size,
                "total_size_bytes": row.total_size,
                "file_count": row.file_count,
                "dir_count": row.dir_count,
                "symlink_count": row.symlink_count,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }

    println!("scan_id: {}", scan.id);
    println!("scan_root: {}", scan.root_path.display());
    if let Some(root) = &root_filter {
        println!("filter_root: {}", root.display());
    }
    println!();

    println!(
        "{:>12} {:>12} {:>8} {:>8} {:>8}  PATH",
        "ALLOCATED", "LOGICAL", "FILES", "DIRS", "LINKS"
    );

    for row in filtered {
        println!(
            "{:>12} {:>12} {:>8} {:>8} {:>8}  {}",
            util::format_bytes(row.allocated_size),
            util::format_bytes(row.total_size),
            row.file_count,
            row.dir_count,
            row.symlink_count,
            row.path.display()
        );
    }

    Ok(())
}

fn read_count(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn load_rows(database: &Database, scan_id: i64) -> Result<Vec<TopRow>> {
    let mut stmt = database.connection().prepare(
        r#"
        SELECT path, allocated_size_bytes, total_size_bytes, file_count, dir_count, symlink_count
        FROM directory_totals
        WHERE scan_id = ?1
        "#,
    )?;

    let rows = stmt
        .query_map(params![scan_id], |row| {
            Ok(TopRow {
                path: PathBuf::from(row.get::<_, String>(0)?),
                allocated_size: read_count(row, 1)?,
                total_size: read_count(row, 2)?,
                file_count: read_count(row, 3)?,
                dir_count: read_count(row, 4)?,
                symlink_count: read_count(row, 5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(rows)
}

fn relative_depth(root: &Path, path: &Path) -> Option<usize> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        Some(0)
    } else {
        Some(rel.components().count())
    }
}
